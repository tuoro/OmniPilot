<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, reactive, ref, watch, type ComponentPublicInstance } from 'vue'
import { RouterLink, useRoute, useRouter } from 'vue-router'
import Icon from '../Icon.vue'
import { Glass } from '../../lib/glass'
import { getSpringEasing, prefersReducedMotion } from '../../lib/motion'
import { SHELL_PAGES, SHELL_PAGE_BY_ID, type ShellPageId } from '../../lib/shellPages'

const route = useRoute()
const router = useRouter()
const tabsRef = ref<HTMLElement | null>(null)
const pillRef = ref<HTMLElement | null>(null)
const orbRef = ref<Element | ComponentPublicInstance | null>(null)
const orbElement = ref<HTMLElement | null>(null)
const itemRefs = new Map<string, HTMLElement>()
const slider = reactive({ width: 0, x: 0, stretch: 0 })
const tabItems = computed(() => SHELL_PAGES.filter((page) => page.id !== 'search'))

const pageId = computed<ShellPageId>(() => {
  const value = route.meta.page
  return typeof value === 'string' && value in SHELL_PAGE_BY_ID ? (value as ShellPageId) : 'home'
})

function toElement(element: Element | ComponentPublicInstance | null): HTMLElement | null {
  if (element instanceof HTMLElement) return element
  if (element && '$el' in element && element.$el instanceof HTMLElement) return element.$el
  return null
}

function setItemRef(id: string, element: Element | ComponentPublicInstance | null): void {
  const node = toElement(element)
  if (node) itemRefs.set(id, node)
  else itemRefs.delete(id)
}

function updateSlider(): void {
  const tabs = tabsRef.value
  const active = itemRefs.get(pageId.value)
  if (!tabs || !active) return
  slider.width = active.offsetWidth
  slider.x = active.offsetLeft
}

/* 按住左右拖：选中块跟着手指走，松手落到手指下的那一格，再换页。 */
const dragging = ref(false)
const over = ref<ShellPageId | null>(null) // 手指下的那一格，换页完成前一直亮着
let pressX: number | null = null
let lastTime = 0
let settle = 0
let dragged = false

function onPointerDown(event: PointerEvent): void {
  dragged = false
  const ready = event.isPrimary && event.button === 0 && !tabsRef.value?.closest('.app.min')
  pressX = ready ? event.clientX : null
}

function onPointerMove(event: PointerEvent): void {
  const tabs = tabsRef.value
  if (!tabs || pressX === null || !event.isPrimary || !(event.buttons & 1)) return
  const starting = !dragging.value
  if (starting && Math.abs(event.clientX - pressX) < 6) return

  const cells = tabItems.value.flatMap(({ id }) => {
    const element = itemRefs.get(id)
    return element ? [{ id, x: element.offsetLeft, width: element.offsetWidth }] : []
  })
  const first = cells[0]
  const last = cells.at(-1)
  if (!first || !last) return
  const finger = event.clientX - tabs.getBoundingClientRect().left
  const cell = cells.find(({ x, width }) => finger < x + width) ?? last
  const from = slider.x
  slider.width = cell.width
  slider.x = Math.min(Math.max(finger - cell.width / 2, first.x), last.x)
  over.value = cell.id

  if (starting) {
    dragging.value = dragged = true
    tabs.setPointerCapture(event.pointerId)
    // 手指不一定按在选中块上，让它很快追上来，而不是跳过去。
    if (!prefersReducedMotion()) {
      pillRef.value?.animate(
        [{ transform: `translateX(${from - slider.x}px)` }, { transform: 'none' }],
        { duration: 250, easing: getSpringEasing() },
      )
    }
  } else if (!prefersReducedMotion()) {
    const speed = Math.abs(slider.x - from) / Math.max(event.timeStamp - lastTime, 1)
    slider.stretch = Math.min(speed * 0.12, 0.18)
    window.clearTimeout(settle)
    settle = window.setTimeout(() => (slider.stretch = 0), 60)
  }
  lastTime = event.timeStamp
}

async function onPointerEnd(event: PointerEvent): Promise<void> {
  pressX = null
  if (!dragging.value) return
  window.clearTimeout(settle)
  slider.stretch = 0
  dragging.value = false
  const target = event.type === 'pointerup' && tabItems.value.find(({ id }) => id === over.value)
  if (target && target.id !== pageId.value) {
    slider.x = itemRefs.get(target.id)?.offsetLeft ?? slider.x
    await router.push(target.path)
  }
  if (dragging.value) return // 换页还没完成又拖了一次
  over.value = null
  updateSlider()
}

/** 拖完松手时浏览器可能还会补一次点击，不能再当成点了某一格；键盘触发的点击 detail 是 0。 */
function onClick(event: MouseEvent): void {
  if (!dragged || !event.detail) return
  event.preventDefault()
  event.stopPropagation()
}

watch(pageId, async () => {
  await nextTick()
  updateSlider()
})

onMounted(() => {
  orbElement.value = toElement(orbRef.value)
  Glass.add(tabsRef.value, 14, 31)
  Glass.add(orbElement.value, 19, 38)
  updateSlider()
  document.fonts?.ready.then(() => updateSlider()).catch(() => undefined)
  window.addEventListener('resize', updateSlider, { passive: true })
})

onBeforeUnmount(() => {
  Glass.remove(tabsRef.value)
  Glass.remove(orbElement.value)
  window.removeEventListener('resize', updateSlider)
  window.clearTimeout(settle)
})
</script>

<template>
  <nav
    ref="tabsRef"
    class="tabs glass"
    aria-label="手机主导航"
    @pointerdown="onPointerDown"
    @pointermove="onPointerMove"
    @pointerup="onPointerEnd"
    @pointercancel="onPointerEnd"
    @dragstart.prevent
    @click.capture="onClick"
  >
    <i
      ref="pillRef"
      aria-hidden="true"
      :class="{ drag: dragging, off: !dragging && pageId === 'search' }"
      :style="{
        width: `${slider.width}px`,
        translate: `${slider.x}px 0`,
        scale: dragging ? `${1.06 + slider.stretch} ${1.06 - slider.stretch / 2}` : undefined,
      }"
    ></i>
    <RouterLink
      v-for="item in tabItems"
      :key="item.id"
      :ref="(element) => setItemRef(item.id, element)"
      :to="item.path"
      class="tab-item"
      :class="{ on: (over ?? pageId) === item.id }"
      :aria-current="pageId === item.id ? 'page' : undefined"
    >
      <Icon :name="item.icon" />
      <span>{{ item.shortLabel }}</span>
    </RouterLink>
  </nav>

  <RouterLink
    ref="orbRef"
    to="/search"
    class="orb glass"
    :class="{ on: pageId === 'search' }"
    aria-label="搜源"
    :aria-current="pageId === 'search' ? 'page' : undefined"
  >
    <Icon name="search" />
  </RouterLink>
</template>
