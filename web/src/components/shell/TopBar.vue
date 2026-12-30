<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, reactive, ref, watch, type ComponentPublicInstance } from 'vue'
import { RouterLink, useRoute, useRouter } from 'vue-router'
import Icon from '../Icon.vue'
import EnginePopover from './EnginePopover.vue'
import { Glass } from '../../lib/glass'
import { SHELL_PAGES, SHELL_PAGE_BY_ID, type ShellPageId } from '../../lib/demoAssets'
import { useShell } from '../../stores/shell'
import { useAuth } from '../../stores/auth'

const route = useRoute()
const router = useRouter()
const { paletteOpen, engineOpen } = useShell()
const { engineOnline, userInitial } = useAuth()
const modKey = /Mac|iPhone|iPad|iPod/.test(navigator.platform) ? '⌘K' : 'Ctrl K'

const navRef = ref<HTMLElement | null>(null)
const searchRef = ref<HTMLElement | null>(null)
const avatarRef = ref<HTMLElement | null>(null)
const itemRefs = new Map<string, HTMLElement>()
const slider = reactive({ width: 0, x: 0 })

const pageId = computed<ShellPageId>(() => {
  const value = route.meta.page
  return typeof value === 'string' && value in SHELL_PAGE_BY_ID ? (value as ShellPageId) : 'home'
})

const avatarAria = computed(() => {
  const status =
    engineOnline.value === false ? '离线' : engineOnline.value === null ? '检查中' : '在线'
  return `引擎状态：${status}，打开引擎菜单`
})

function setItemRef(id: string, element: Element | ComponentPublicInstance | null): void {
  const node =
    element instanceof HTMLElement
      ? element
      : element && '$el' in element && element.$el instanceof HTMLElement
        ? element.$el
        : null
  if (node) itemRefs.set(id, node)
  else itemRefs.delete(id)
}

function updateSlider(): void {
  const nav = navRef.value
  const active = itemRefs.get(pageId.value)
  if (!nav || !active) return
  slider.width = active.offsetWidth
  slider.x = active.offsetLeft
}

function openPalette(): void {
  paletteOpen.value = true
}

function toggleEngine(): void {
  engineOpen.value = !engineOpen.value
}

function goHome(): void {
  if (route.path !== '/') void router.push('/')
}

watch(pageId, async () => {
  await nextTick()
  updateSlider()
})

onMounted(() => {
  Glass.add(navRef.value, 15, 30)
  Glass.add(searchRef.value, 14, 27)
  Glass.add(avatarRef.value, 15, 30)
  updateSlider()
  document.fonts?.ready.then(() => updateSlider()).catch(() => undefined)
  window.addEventListener('resize', updateSlider, { passive: true })
})

onBeforeUnmount(() => {
  Glass.remove(navRef.value)
  Glass.remove(searchRef.value)
  Glass.remove(avatarRef.value)
  window.removeEventListener('resize', updateSlider)
})
</script>

<template>
  <header class="top">
    <button class="brand" type="button" aria-label="OmniPilot 首页" @click="goHome">
      <svg viewBox="0 0 32 32" aria-hidden="true">
        <circle cx="16" cy="16" r="13.2" fill="none" stroke="currentColor" stroke-width="2.6" />
        <path d="M5.100 20.900A12 12 0 0 0 26.900 11.100z" fill="currentColor" />
      </svg>
      <span>OmniPilot</span>
    </button>

    <nav ref="navRef" class="nav glass" aria-label="主导航">
      <i
        aria-hidden="true"
        :style="{ width: `${slider.width}px`, translate: `${slider.x}px 0` }"
      ></i>
      <RouterLink
        v-for="item in SHELL_PAGES"
        :key="item.id"
        :ref="(element) => setItemRef(item.id, element)"
        :to="item.path"
        class="nav-item"
        :class="{ on: pageId === item.id }"
        :aria-current="pageId === item.id ? 'page' : undefined"
      >
        {{ item.label }}
      </RouterLink>
    </nav>

    <div class="tr">
      <button
        ref="searchRef"
        class="cmdk glass"
        type="button"
        aria-label="搜索或粘贴，打开命令面板"
        aria-keyshortcuts="Meta+K Control+K"
        @click="openPalette"
      >
        <Icon name="search" />
        <span>搜索或粘贴</span>
        <kbd>{{ modKey }}</kbd>
      </button>
      <button
        ref="avatarRef"
        class="av glass"
        :class="{ warn: engineOnline === false }"
        type="button"
        :aria-label="avatarAria"
        aria-haspopup="menu"
        :aria-expanded="engineOpen"
        @click="toggleEngine"
      >
        <b>{{ userInitial }}</b>
      </button>
    </div>

    <EnginePopover v-model:open="engineOpen" :anchor="avatarRef" />
  </header>
</template>
