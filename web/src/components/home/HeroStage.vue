<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import AppButton from '../AppButton.vue'
import BadgeList from '../BadgeList.vue'
import { Glass } from '../../lib/glass'
import { HeroRenderer } from '../../lib/hero'
import { heroFade } from '../../lib/tint'
import { heroVisible } from '../../stores/shell'
import { useTheme } from '../../stores/theme'
import type { HeroSlide } from './types'

const props = withDefaults(
  defineProps<{
    slides: HeroSlide[]
    activeIndex: number
    progress?: number
  }>(),
  {
    progress: 0,
  },
)

const emit = defineEmits<{
  select: [index: number]
  primary: []
  secondary: []
}>()

const sectionRef = ref<HTMLElement | null>(null)
const canvasRef = ref<HTMLCanvasElement | null>(null)
const isPhone = ref(
  typeof window !== 'undefined' && window.matchMedia('(max-width: 700px)').matches,
)
const imageFailed = ref(false)

const renderer = new HeroRenderer()
let mediaQuery: MediaQueryList | null = null
let scrollEl: HTMLElement | null = null
let preloadTimer: number | undefined

const current = computed<HeroSlide | null>(() => {
  if (props.slides.length === 0) return null
  const index = Math.min(Math.max(props.activeIndex, 0), props.slides.length - 1)
  return props.slides[index] ?? null
})

const displayImage = computed(() => {
  const slide = current.value
  if (!slide) return null
  return isPhone.value ? (slide.poster ?? slide.backdrop) : (slide.backdrop ?? slide.poster)
})

const { theme } = useTheme()
/** 浅色下大图下缘的颜色，跟着当前影片走。 */
const fade = ref('')
watch(
  [displayImage, theme],
  async ([image, skin]) => {
    if (!image || skin !== 'light') return
    const value = await heroFade(image)
    if (displayImage.value === image) fade.value = value
  },
  { immediate: true },
)

function computeActive(): boolean {
  if (typeof document !== 'undefined' && document.hidden) return false
  const section = sectionRef.value
  if (!section) return false
  const top = scrollEl ? scrollEl.scrollTop : 0
  return top < section.offsetHeight
}

function syncActive(): void {
  renderer.setActive(computeActive())
}

function showCurrent(): void {
  const slide = current.value
  if (!slide || isPhone.value) return
  void renderer.show(slide.key, slide.backdrop ?? slide.poster, null, 0.5)
}

function preloadAll(): void {
  if (isPhone.value) return
  for (const slide of props.slides) {
    const image = slide.backdrop ?? slide.poster
    if (image) renderer.preload(slide.key, image, null, 0.5)
  }
}

function syncCanvas(): void {
  if (isPhone.value) {
    renderer.destroy()
    return
  }
  const canvas = canvasRef.value
  if (!canvas) return
  renderer.mount(canvas)
  syncActive()
  showCurrent()
  if (preloadTimer !== undefined) window.clearTimeout(preloadTimer)
  preloadTimer = window.setTimeout(() => {
    preloadTimer = undefined
    preloadAll()
  }, 600)
}

function addGlass(): void {
  const button = sectionRef.value?.querySelector<HTMLElement>('.hero-second')
  if (button) Glass.add(button, 11, 20, true)
  Glass.poke(1300)
}

function onPhoneChange(event: MediaQueryListEvent): void {
  isPhone.value = event.matches
}

function onImageLoad(): void {
  imageFailed.value = false
  Glass.poke(1300)
}

function onImageError(): void {
  imageFailed.value = true
  Glass.poke(1300)
}

function onPointerMove(event: PointerEvent): void {
  if (event.pointerType !== 'mouse' || isPhone.value) return
  const app = document.getElementById('app')
  if (!app) return
  const rect = app.getBoundingClientRect()
  if (rect.width <= 0 || rect.height <= 0) return
  renderer.look(
    ((event.clientX - rect.left) / rect.width - 0.5) * 2,
    -((event.clientY - rect.top) / rect.height - 0.5) * 1.4,
  )
}

function onVisibilityChange(): void {
  syncActive()
}

watch(isPhone, async () => {
  await nextTick()
  syncCanvas()
})

watch(
  () => current.value?.key,
  async () => {
    imageFailed.value = false
    Glass.poke(1300)
    showCurrent()
    await nextTick()
    addGlass()
  },
)

watch(
  () => current.value?.backdrop ?? current.value?.poster,
  () => {
    imageFailed.value = false
    showCurrent()
  },
)

watch(
  () => props.slides.length,
  async () => {
    await nextTick()
    preloadAll()
  },
)

onMounted(async () => {
  heroVisible.value = true
  mediaQuery = window.matchMedia('(max-width: 700px)')
  isPhone.value = mediaQuery.matches
  mediaQuery.addEventListener('change', onPhoneChange)
  scrollEl = sectionRef.value?.closest('.scroll') as HTMLElement | null
  scrollEl?.addEventListener('scroll', syncActive, { passive: true })
  document.addEventListener('visibilitychange', onVisibilityChange)
  await nextTick()
  syncCanvas()
  addGlass()
})

onBeforeUnmount(() => {
  heroVisible.value = false
  if (preloadTimer !== undefined) {
    window.clearTimeout(preloadTimer)
    preloadTimer = undefined
  }
  mediaQuery?.removeEventListener('change', onPhoneChange)
  scrollEl?.removeEventListener('scroll', syncActive)
  document.removeEventListener('visibilitychange', onVisibilityChange)
  renderer.destroy()
})
</script>

<template>
  <section
    ref="sectionRef"
    class="hero dk"
    @pointermove="onPointerMove"
  >
    <Transition name="hf">
      <div
        v-if="theme === 'light'"
        :key="fade"
        class="hf"
        :style="{ background: fade }"
        aria-hidden="true"
      ></div>
    </Transition>
    <div class="hm" :class="{ failed: imageFailed, soft: !isPhone && !current?.backdrop }">
      <img
        v-if="displayImage && !imageFailed"
        :src="displayImage"
        alt=""
        crossorigin="anonymous"
        decoding="async"
        :loading="activeIndex === 0 ? 'eager' : 'lazy'"
        @load="onImageLoad"
        @error="onImageError"
      />
      <canvas v-if="!isPhone" ref="canvasRef" aria-hidden="true"></canvas>
      <div class="hs" aria-hidden="true"></div>
    </div>

    <div v-if="current" class="hc">
      <h1 class="hero-title">{{ current.title }}</h1>
      <div class="mt">
        <span v-for="item in current.meta" :key="item">{{ item }}</span>
        <BadgeList :labels="current.badges" />
      </div>
      <slot name="line"><p class="hero-line">{{ current.line }}</p></slot>
      <div class="ac">
        <AppButton
          :label="current.primaryLabel"
          variant="pri"
          size="hero"
          :icon="current.primaryIcon"
          :state="current.primaryState ?? 'idle'"
          :loading-text="current.primaryLoadingText ?? '处理中'"
          :success-text="current.primarySuccessText ?? '已完成'"
          :error-text="current.primaryErrorText ?? '操作失败'"
          :disabled="current.primaryDisabled"
          @click="emit('primary')"
        />
        <AppButton
          class="hero-second"
          :label="current.secondaryLabel"
          variant="glass"
          size="hero"
          :icon="current.secondaryIcon"
          :disabled="current.secondaryDisabled"
          @click="emit('secondary')"
        />
      </div>
      <div class="nt">{{ current.note }}</div>
      <p v-if="current.errorText" class="hero-error" role="alert">{{ current.errorText }}</p>
    </div>

    <div v-if="slides.length > 1" class="hr" role="tablist" aria-label="精选">
      <button
        v-for="(slide, index) in slides"
        :key="slide.key"
        type="button"
        role="tab"
        :aria-label="slide.title"
        :aria-selected="index === activeIndex"
        :class="{ on: index === activeIndex }"
        @click="emit('select', index)"
      >
        <img
          :src="slide.backdrop ?? slide.poster ?? undefined"
          alt=""
          crossorigin="anonymous"
          loading="lazy"
          decoding="async"
        />
        <i :style="index === activeIndex ? { '--p': String(progress) } : undefined"></i>
      </button>
    </div>
    <slot />
  </section>
</template>
