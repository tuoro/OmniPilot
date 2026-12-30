<script setup lang="ts">
import { computed, reactive, ref, watch, type CSSProperties } from 'vue'
import { prefersReducedMotion } from '../lib/motion'
import Icon from './Icon.vue'

const props = withDefaults(
  defineProps<{
    title: string
    subtitle?: string
    src?: string | null
    alt?: string
    square?: boolean
  }>(),
  {
    subtitle: '',
    src: null,
    square: false,
  },
)

const emit = defineEmits<{
  click: [event: MouseEvent]
}>()

const pi = ref<HTMLElement | null>(null)
const loaded = ref(false)
const failed = ref(false)
const tilt = reactive({
  rx: '0deg',
  ry: '0deg',
  mx: '50%',
  my: '0%',
})

const showImage = computed(() => Boolean(props.src) && !failed.value)
const tiltStyle = computed<CSSProperties>(() => ({
  '--rx': tilt.rx,
  '--ry': tilt.ry,
  '--mx': tilt.mx,
  '--my': tilt.my,
}))

watch(
  () => props.src,
  () => {
    loaded.value = false
    failed.value = false
    resetTilt()
  },
)

function resetTilt(): void {
  tilt.rx = '0deg'
  tilt.ry = '0deg'
  tilt.mx = '50%'
  tilt.my = '0%'
}

function onPointerMove(event: PointerEvent): void {
  if (event.pointerType !== 'mouse' || prefersReducedMotion()) return
  const element = pi.value
  if (!element) return
  const rect = element.getBoundingClientRect()
  if (rect.width === 0 || rect.height === 0) return
  const px = Math.min(1, Math.max(0, (event.clientX - rect.left) / rect.width))
  const py = Math.min(1, Math.max(0, (event.clientY - rect.top) / rect.height))
  tilt.ry = `${(px - 0.5) * 13}deg`
  tilt.rx = `${(0.5 - py) * 10}deg`
  tilt.mx = `${px * 100}%`
  tilt.my = `${py * 100}%`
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
  <button class="po" :class="{ square }" type="button" @click="emit('click', $event)">
    <span
      ref="pi"
      class="pi"
      :style="tiltStyle"
      @pointermove="onPointerMove"
      @pointerleave="resetTilt"
    >
      <span class="poster-fallback" aria-hidden="true">
        <Icon name="film" />
      </span>
      <img
        v-if="showImage"
        :src="src ?? undefined"
        :alt="alt ?? title"
        crossorigin="anonymous"
        loading="lazy"
        decoding="async"
        :class="{ loaded }"
        @load="onLoad"
        @error="onError"
      />
    </span>
    <span class="cp">
      <b class="el">{{ title }}</b>
      <span v-if="subtitle" class="el">{{ subtitle }}</span>
    </span>
  </button>
</template>
