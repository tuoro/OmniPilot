import { computed, readonly, ref } from 'vue'

export type Theme = 'dark' | 'light'

const STORAGE_KEY = 'omnipilot.theme'

const theme = ref<Theme>('dark')
const manualNoblur = ref(false)
const reducedTransparency = ref(false)
const backdropSupported = ref(true)
const noblur = computed(
  () => manualNoblur.value || reducedTransparency.value || !backdropSupported.value,
)

let initialized = false
let transparencyQuery: MediaQueryList | null = null

function syncNoblurClass(): void {
  if (typeof document === 'undefined') return
  document.documentElement.classList.toggle('noblur', noblur.value)
}

function applyTheme(value: Theme): void {
  theme.value = value
  if (typeof document === 'undefined') return
  document.documentElement.dataset.skin = value
  const meta = document.querySelector<HTMLMetaElement>('meta[name="theme-color"]')
  if (meta) meta.content = value === 'light' ? '#f3f3f6' : '#060608'
  try {
    localStorage.setItem(STORAGE_KEY, value)
  } catch {
    // Private browsing and blocked storage should not break the theme switch.
  }
}

export function setTheme(value: Theme): void {
  applyTheme(value)
}

export function toggleTheme(): void {
  setTheme(theme.value === 'dark' ? 'light' : 'dark')
}

export function setNoblurSimulation(value: boolean): void {
  manualNoblur.value = value
  syncNoblurClass()
}

function detectNoblur(): void {
  const supported =
    typeof CSS !== 'undefined' &&
    typeof CSS.supports === 'function' &&
    (CSS.supports('backdrop-filter', 'blur(1px)') ||
      CSS.supports('-webkit-backdrop-filter', 'blur(1px)'))
  backdropSupported.value = supported
  reducedTransparency.value = transparencyQuery?.matches ?? false
  syncNoblurClass()
}

export function initTheme(): void {
  if (initialized || typeof window === 'undefined') return
  initialized = true
  let stored: string | null = null
  try {
    stored = localStorage.getItem(STORAGE_KEY)
  } catch {
    // Ignore unavailable storage and keep the default dark skin.
  }
  applyTheme(stored === 'light' || stored === 'dark' ? stored : 'dark')
  transparencyQuery = window.matchMedia('(prefers-reduced-transparency: reduce)')
  detectNoblur()
  transparencyQuery.addEventListener('change', detectNoblur)
}

export function useTheme() {
  initTheme()
  return {
    theme: readonly(theme),
    noblur: readonly(noblur),
    manualNoblur: readonly(manualNoblur),
    reducedTransparency: readonly(reducedTransparency),
    backdropSupported: readonly(backdropSupported),
    setTheme,
    toggleTheme,
    setNoblurSimulation,
  }
}
