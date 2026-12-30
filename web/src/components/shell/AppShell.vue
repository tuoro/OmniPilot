<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { RouterView, useRoute } from 'vue-router'
import AmbientLight from './AmbientLight.vue'
import CommandPalette from './CommandPalette.vue'
import LiveCapsule from './LiveCapsule.vue'
import TabBar from './TabBar.vue'
import TopBar from './TopBar.vue'
import AppButton from '../AppButton.vue'
import { Glass } from '../../lib/glass'
import { amb } from '../../lib/ambient'
import { inkSoon, startInk } from '../../lib/ink'
import { SHELL_PAGE_BY_ID, type ShellPageId } from '../../lib/demoAssets'
import { useTheme } from '../../stores/theme'
import { useShell } from '../../stores/shell'

const route = useRoute()
const { theme } = useTheme()
const shell = useShell()
const {
  tabsCollapsed,
  signedOut,
  paletteOpen,
  engineOpen,
  engineOnline,
  tickDemoDownloads,
  signInDemo,
} = shell

const appRef = ref<HTMLElement | null>(null)
const scrollRef = ref<HTMLElement | null>(null)
const edgeVisible = ref(false)
const onpic = ref(false)

let stopInk: (() => void) | null = null
let ticker: number | undefined
let lastScrollTop = 0
let pageGlassButtons: HTMLElement[] = []
let lit: HTMLElement | null = null

function syncAppClasses(): void {
  const app = appRef.value
  if (!app) return
  app.classList.toggle('min', tabsCollapsed.value)
  app.classList.toggle('onpic', onpic.value)
}

const pageId = computed<ShellPageId>(() => {
  const value = route.meta.page
  return typeof value === 'string' && value in SHELL_PAGE_BY_ID ? (value as ShellPageId) : 'home'
})

function updateScrollState(): void {
  const scroll = scrollRef.value
  const app = appRef.value
  if (!scroll || !app) return
  const y = scroll.scrollTop
  edgeVisible.value = y > 40

  const hero = document.querySelector<HTMLElement>('#page .hm')
  const over = pageId.value === 'home' && !!hero && y < hero.offsetHeight - 270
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

function onPageScroll(): void {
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
  engineOnline.value = false
}

function syncPageGlass(): void {
  for (const element of pageGlassButtons) Glass.remove(element)
  pageGlassButtons = Array.from(document.querySelectorAll<HTMLElement>('#page .btn.glass'))
  for (const element of pageGlassButtons) Glass.add(element, 11, 20, true)
}

function resetForRoute(): void {
  tabsCollapsed.value = false
  lastScrollTop = 0
  edgeVisible.value = false
  onpic.value = false
  const scroll = scrollRef.value
  if (scroll) scroll.scrollTop = 0
}

watch(
  () => route.fullPath,
  async () => {
    resetForRoute()
    const page = SHELL_PAGE_BY_ID[pageId.value]
    amb(page.id, page.ambientOpacity)
    document.title = `${page.title} · OmniPilot`
    await nextTick()
    syncPageGlass()
    updateScrollState()
    inkSoon(0)
    Glass.poke(1300)
  },
)

watch(theme, async () => {
  await nextTick()
  Glass.poke(320)
  inkSoon(0)
})

watch(paletteOpen, (open) => {
  if (open) engineOpen.value = false
})

watch(engineOpen, (open) => {
  if (open) paletteOpen.value = false
})

watch([tabsCollapsed, onpic], syncAppClasses, { flush: 'post' })

watch(signedOut, async (out) => {
  if (out) {
    appRef.value?.classList.remove('min', 'onpic')
    return
  }
  await nextTick()
  const page = SHELL_PAGE_BY_ID[pageId.value]
  amb(page.id, page.ambientOpacity)
  syncPageGlass()
  updateScrollState()
  inkSoon(0)
  Glass.poke(1300)
})

onMounted(() => {
  appRef.value = document.getElementById('app')
  const app = appRef.value
  const page = SHELL_PAGE_BY_ID[pageId.value]
  amb(page.id, page.ambientOpacity)
  document.title = `${page.title} · OmniPilot`
  syncPageGlass()
  updateScrollState()
  syncAppClasses()
  stopInk = startInk()
  ticker = window.setInterval(tickDemoDownloads, 1000)
  Glass.poke(1300)
  inkSoon(30)

  app?.addEventListener('pointermove', handleSpotlight, { passive: true })
  app?.addEventListener('pointerdown', handleSpotlight, { passive: true })
  app?.addEventListener('pointerleave', handleSpotlight, { passive: true })
  app?.addEventListener('pointerup', handleSpotlightUp, { passive: true })
  window.addEventListener('resize', onResize, { passive: true })
  window.addEventListener('offline', handleOffline)
})

onBeforeUnmount(() => {
  const app = appRef.value
  app?.classList.remove('min', 'onpic')
  app?.removeEventListener('pointermove', handleSpotlight)
  app?.removeEventListener('pointerdown', handleSpotlight)
  app?.removeEventListener('pointerleave', handleSpotlight)
  app?.removeEventListener('pointerup', handleSpotlightUp)
  window.removeEventListener('resize', onResize)
  window.removeEventListener('offline', handleOffline)
  if (ticker !== undefined) window.clearInterval(ticker)
  stopInk?.()
  stopInk = null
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

    <template v-if="!signedOut">
      <main id="app-content" ref="scrollRef" class="scroll" @scroll.passive="onScroll">
        <div id="page" class="page" @scroll.capture.passive="onPageScroll">
          <RouterView v-slot="{ Component }">
            <Transition name="page">
              <component :is="Component" :key="route.path" />
            </Transition>
          </RouterView>
        </div>
      </main>
      <div class="edge" :class="{ on: edgeVisible }" aria-hidden="true"></div>
      <TopBar />
      <LiveCapsule />
      <TabBar />
      <CommandPalette />
    </template>

    <div v-else class="op-signedout">
      <section class="op-signedout-card glass pan">
        <p class="op-kicker mono">OMNIPILOT</p>
        <h1>已退出登录</h1>
        <p>所有设备均已退出（演示）。第 3 步接入真实登录后，这里会返回登录页。</p>
        <AppButton label="重新进入演示" variant="pri" @click="signInDemo" />
      </section>
    </div>
  </div>
</template>
