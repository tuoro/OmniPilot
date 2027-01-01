<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { RouterView, useRoute } from 'vue-router'
import AmbientLight from './AmbientLight.vue'
import CommandPalette from './CommandPalette.vue'
import LiveCapsule from './LiveCapsule.vue'
import TabBar from './TabBar.vue'
import TopBar from './TopBar.vue'
import MediaDetailDrawer from '../MediaDetailDrawer.vue'
import { Glass } from '../../lib/glass'
import { inkSoon, startInk } from '../../lib/ink'
import { SHELL_PAGE_BY_ID, type ShellPageId } from '../../lib/shellPages'
import { pageTop, scrollPageToTop, watchPageScroll } from '../../lib/pageScroll'
import { usePoller } from '../../lib/poller'
import { useTheme } from '../../stores/theme'
import { heroVisible, useShell } from '../../stores/shell'
import { useAuth } from '../../stores/auth'
import { applyPageAmbient } from '../../stores/ambient'
import { detailOpen } from '../../stores/detail'
import { refreshAllLive, startLivePolling, type LivePollers } from '../../stores/live'
import { resetSessionState } from '../../stores/session'

const route = useRoute()
const { theme } = useTheme()
const shell = useShell()
const { tabsCollapsed, paletteOpen, engineOpen } = shell
const { markEngineOffline, checkEngineHealth } = useAuth()

// 每 15 秒静默探测一次引擎（页面隐藏时暂停），断线与恢复都会自动反映。
usePoller({
  interval: 15_000,
  immediate: false,
  task: async () => {
    await checkEngineHealth({ silent: true })
  },
})

const appRef = ref<HTMLElement | null>(null)
const scrolled = ref(false)
const onpic = ref(false)

let stopInk: (() => void) | null = null
let stopScroll: (() => void) | null = null
let livePollers: LivePollers | null = null
let lastScrollTop = 0
let pageGlassButtons: HTMLElement[] = []
let lit: HTMLElement | null = null

function syncAppClasses(): void {
  const app = appRef.value
  if (!app) return
  app.classList.toggle('min', tabsCollapsed.value)
  app.classList.toggle('onpic', onpic.value)
  app.classList.toggle('scrolled', scrolled.value)
}

const pageId = computed<ShellPageId>(() => {
  const value = route.meta.page
  return typeof value === 'string' && value in SHELL_PAGE_BY_ID ? (value as ShellPageId) : 'home'
})

function updateScrollState(): void {
  const app = appRef.value
  if (!app) return
  const y = pageTop()
  scrolled.value = y > 40

  const hero = document.querySelector<HTMLElement>('#page .hm')
  const over =
    heroVisible.value &&
    !!hero &&
    y < hero.offsetHeight - Math.min(270, hero.offsetHeight * 0.4)
  onpic.value = over

  const liveExpanded = document.querySelector('.live.ex') !== null
  if (app.clientWidth <= 700 && !liveExpanded) {
    const delta = y - lastScrollTop
    if (delta > 8 && y > 90) tabsCollapsed.value = true
    else if (delta < -8 || y < 40) tabsCollapsed.value = false
  } else if (app.clientWidth > 700) {
    tabsCollapsed.value = false
  }
  lastScrollTop = y
}

function onScroll(): void {
  updateScrollState()
  Glass.poke(600)
  inkSoon(30)
}

function onShelfScroll(): void {
  Glass.poke(120)
}

function onResize(): void {
  const app = appRef.value
  if (app && app.clientWidth > 700) tabsCollapsed.value = false
  updateScrollState()
  Glass.poke(600)
  inkSoon(30)
}

function handleSpotlight(event: Event): void {
  if (event.type === 'pointerdown') Glass.poke(700)
  const pointer = event as PointerEvent
  const target = pointer.target instanceof Element ? pointer.target : null
  const glass =
    event.type !== 'pointerleave' && target ? target.closest<HTMLElement>('.glass') : null
  const next =
    glass && (pointer.pointerType === 'mouse' || event.type === 'pointerdown' || glass === lit)
      ? glass
      : null
  if (lit && lit !== next) lit.style.removeProperty('--gl')
  lit = next
  if (next) {
    const rect = next.getBoundingClientRect()
    next.style.setProperty('--mx', `${pointer.clientX - rect.left}px`)
    next.style.setProperty('--my', `${pointer.clientY - rect.top}px`)
    next.style.setProperty('--gl', '1')
  }
}

function handleSpotlightUp(event: Event): void {
  const pointer = event as PointerEvent
  if (pointer.pointerType !== 'mouse' && lit) {
    lit.style.removeProperty('--gl')
    lit = null
  }
}

function handleOffline(): void {
  markEngineOffline()
}

function handleOnline(): void {
  void checkEngineHealth()
}

function syncPageGlass(): void {
  for (const element of pageGlassButtons) Glass.remove(element)
  pageGlassButtons = Array.from(document.querySelectorAll<HTMLElement>('#page .btn.glass'))
  for (const element of pageGlassButtons) Glass.add(element, 11, 20, true)
}

function resetForRoute(): void {
  tabsCollapsed.value = false
  lastScrollTop = 0
  scrolled.value = false
  onpic.value = false
  scrollPageToTop()
}

watch(
  () => route.fullPath,
  async () => {
    resetForRoute()
    const page = SHELL_PAGE_BY_ID[pageId.value]
    if (!detailOpen.value) applyPageAmbient(pageId.value)
    document.title = `${page.title} · OmniPilot`
    await nextTick()
    syncPageGlass()
    updateScrollState()
    inkSoon(0)
    Glass.poke(1300)
    if (livePollers) {
      void livePollers.downloads.trigger()
      if (pageId.value === 'home' || pageId.value === 'transfer') {
        void livePollers.transfers.trigger()
      }
    }
  },
)

watch(heroVisible, async () => {
  await nextTick()
  updateScrollState()
  inkSoon(0)
})

watch(theme, async () => {
  await nextTick()
  Glass.poke(320)
  inkSoon(0)
})

watch(detailOpen, (open) => {
  if (!open) applyPageAmbient(pageId.value)
})

watch(paletteOpen, (open) => {
  if (open) engineOpen.value = false
})

watch(engineOpen, (open) => {
  if (open) paletteOpen.value = false
})

watch([tabsCollapsed, onpic, scrolled], syncAppClasses, { flush: 'post' })

onMounted(() => {
  paletteOpen.value = false
  engineOpen.value = false
  tabsCollapsed.value = false
  appRef.value = document.getElementById('app')
  const app = appRef.value
  const page = SHELL_PAGE_BY_ID[pageId.value]
  applyPageAmbient(pageId.value)
  document.title = `${page.title} · OmniPilot`
  syncPageGlass()
  updateScrollState()
  syncAppClasses()
  stopInk = startInk()
  stopScroll = watchPageScroll(onScroll)
  livePollers = startLivePolling(() => pageId.value)
  void refreshAllLive()
  Glass.poke(1300)
  inkSoon(30)

  app?.addEventListener('pointermove', handleSpotlight, { passive: true })
  app?.addEventListener('pointerdown', handleSpotlight, { passive: true })
  app?.addEventListener('pointerleave', handleSpotlight, { passive: true })
  app?.addEventListener('pointerup', handleSpotlightUp, { passive: true })
  window.addEventListener('resize', onResize, { passive: true })
  window.addEventListener('offline', handleOffline)
  window.addEventListener('online', handleOnline)
})

onBeforeUnmount(() => {
  const app = appRef.value
  app?.classList.remove('min', 'onpic', 'scrolled')
  app?.removeEventListener('pointermove', handleSpotlight)
  app?.removeEventListener('pointerdown', handleSpotlight)
  app?.removeEventListener('pointerleave', handleSpotlight)
  app?.removeEventListener('pointerup', handleSpotlightUp)
  window.removeEventListener('resize', onResize)
  window.removeEventListener('offline', handleOffline)
  window.removeEventListener('online', handleOnline)
  livePollers?.stop()
  livePollers = null
  resetSessionState()
  stopInk?.()
  stopInk = null
  stopScroll?.()
  stopScroll = null
  for (const element of pageGlassButtons) Glass.remove(element)
  pageGlassButtons = []
  if (lit) {
    lit.style.removeProperty('--gl')
    lit = null
  }
})
</script>

<template>
  <div class="shell-root">
    <AmbientLight />

    <main id="app-content" class="scroll">
      <div id="page" class="page" @scroll.capture.passive="onShelfScroll">
        <RouterView v-slot="{ Component }">
          <Transition name="page">
            <component :is="Component" :key="String(route.name)" />
          </Transition>
        </RouterView>
      </div>
    </main>
    <div class="bars bars-top">
      <TopBar />
    </div>
    <div class="bars">
      <LiveCapsule />
      <TabBar />
    </div>
    <CommandPalette />
    <MediaDetailDrawer />
  </div>
</template>
