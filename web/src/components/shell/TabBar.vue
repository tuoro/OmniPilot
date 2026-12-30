<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, reactive, ref, watch, type ComponentPublicInstance } from 'vue'
import { RouterLink, useRoute } from 'vue-router'
import Icon from '../Icon.vue'
import { Glass } from '../../lib/glass'
import { SHELL_PAGES, SHELL_PAGE_BY_ID, type ShellPageId } from '../../lib/demoAssets'

const route = useRoute()
const tabsRef = ref<HTMLElement | null>(null)
const orbRef = ref<Element | ComponentPublicInstance | null>(null)
const orbElement = ref<HTMLElement | null>(null)
const itemRefs = new Map<string, HTMLElement>()
const slider = reactive({ width: 0, x: 0 })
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
})
</script>

<template>
  <nav ref="tabsRef" class="tabs glass" aria-label="手机主导航">
    <i
      aria-hidden="true"
      :style="{ width: `${slider.width}px`, translate: `${slider.x}px 0` }"
    ></i>
    <RouterLink
      v-for="item in tabItems"
      :key="item.id"
      :ref="(element) => setItemRef(item.id, element)"
      :to="item.path"
      class="tab-item"
      :class="{ on: pageId === item.id }"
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
