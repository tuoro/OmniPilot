<script setup lang="ts">
import { computed, ref, watch } from 'vue'
import Icon from './Icon.vue'

type WideEpisodeState = 'have' | 'downloading' | 'pending'

interface WideEpisode {
  state: WideEpisodeState
  progress?: number
}

const props = withDefaults(
  defineProps<{
    title: string
    subtitle?: string
    src?: string | null
    alt?: string
    episodes?: WideEpisode[]
    paused?: boolean
  }>(),
  {
    subtitle: '',
    src: null,
    episodes: () => [],
    paused: false,
  },
)

const emit = defineEmits<{
  click: [event: MouseEvent]
}>()

const loaded = ref(false)
const failed = ref(false)

const showImage = computed(() => Boolean(props.src) && !failed.value)
const hasEpisodes = computed(() => props.episodes.length > 0)

watch(
  () => props.src,
  () => {
    loaded.value = false
    failed.value = false
  },
)

function episodeProgress(episode: WideEpisode): number {
  return Math.min(1, Math.max(0, (episode.progress ?? 0) / 100))
}

function onLoad(): void {
  loaded.value = true
  failed.value = false
}

function onError(): void {
  loaded.value = false
  failed.value = true
}
</script>

<template>
  <button
    class="wide-card"
    :class="{ pz: paused, 'has-eps': hasEpisodes }"
    type="button"
    @click="emit('click', $event)"
  >
    <span class="im">
      <span class="wide-fallback" aria-hidden="true">
        <Icon name="film" />
      </span>
      <img
        v-if="showImage"
        class="bg"
        :src="src ?? undefined"
        :alt="alt ?? title"
        crossorigin="anonymous"
        loading="lazy"
        decoding="async"
        :class="{ loaded }"
        @load="onLoad"
        @error="onError"
      />
      <span class="sc" aria-hidden="true"></span>
      <span class="wide-title el">{{ title }}</span>
      <span v-if="hasEpisodes" class="eps" aria-hidden="true">
        <i
          v-for="(episode, index) in episodes"
          :key="index"
          :class="{ h: episode.state === 'have' }"
        >
          <u
            v-if="episode.state === 'downloading'"
            :style="{ transform: `scaleX(${episodeProgress(episode)})` }"
          ></u>
        </i>
      </span>
    </span>
    <span v-if="subtitle" class="cp">
      <span class="el">{{ subtitle }}</span>
    </span>
  </button>
</template>
