<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useRouter } from 'vue-router'
import Icon, { type IconName } from '../Icon.vue'
import { useModalOverlay } from '../../lib/overlay'
import { prefersReducedMotion } from '../../lib/motion'
import { POSTER_IMAGES, SEED_SAMPLES, SHELL_PAGES, type DemoTitle } from '../../lib/demoAssets'
import { recognizeSeed, type Recognition } from '../../lib/recognize'
import { useShell } from '../../stores/shell'
import { useAuth } from '../../stores/auth'
import { useTheme } from '../../stores/theme'

interface PaletteItem {
  id: string
  group: string
  label: string
  hint?: string
  icon?: IconName
  kb?: string
  disabled?: boolean
  poster?: string
  run: () => void
  alt?: () => void
}

interface PaletteGroup {
  name: string
  items: { item: PaletteItem; index: number }[]
}

const router = useRouter()
const {
  paletteOpen,
  engineOpen,
  lastInspectionLabel,
  canToggleDownloads,
  toggleDownloadsLabel,
  setSearch,
  addTracking,
  findTracked,
  inspectAllTrackings,
  toggleAllDownloads,
} = useShell()
const { theme, toggleTheme } = useTheme()
const { engineStatusLabel, isSuperuser } = useAuth()

const dialogRef = ref<HTMLElement | null>(null)
const inputRef = ref<HTMLInputElement | null>(null)
const query = ref('')
const debouncedQuery = ref('')
const pending = ref(false)
const activeIndex = ref(0)
let debounceTimer: number | undefined
const isMac = /Mac|iPhone|iPad|iPod/.test(navigator.platform)
const modEnter = isMac ? '⌘↵' : 'Ctrl ↵'

const { rendered, active, onBackdrop } = useModalOverlay({
  open: () => paletteOpen.value,
  onClose: () => closePalette(),
  dialogRef,
  inertTarget: () => '#app-content',
})

const recognition = computed<Recognition | null>(() => {
  const value = debouncedQuery.value.trim()
  return value ? recognizeSeed(value) : null
})

function closePalette(): void {
  paletteOpen.value = false
}

function clearDebounce(): void {
  if (debounceTimer !== undefined) {
    window.clearTimeout(debounceTimer)
    debounceTimer = undefined
  }
}

function scheduleRecognition(value: string): void {
  clearDebounce()
  const trimmed = value.trim()
  if (!trimmed) {
    debouncedQuery.value = ''
    pending.value = false
    return
  }
  pending.value = true
  debounceTimer = window.setTimeout(() => {
    debouncedQuery.value = trimmed
    pending.value = false
    debounceTimer = undefined
  }, 250)
}

function useSample(sample: string): void {
  query.value = sample
  void nextTick(() => {
    inputRef.value?.focus({ preventScroll: true })
  })
}

function runSearch(recognitionValue: Recognition): void {
  setSearch(recognitionValue.raw, recognitionValue)
  closePalette()
  void router.push('/search')
}

function runTrack(recognitionValue: Recognition): void {
  addTracking(recognitionValue)
  closePalette()
  void router.push('/track')
}

function runCandidate(candidate: DemoTitle): void {
  const nextRecognition = recognizeSeed(candidate.title)
  setSearch(candidate.title, nextRecognition)
  closePalette()
  void router.push('/search')
}

function goPage(path: string): void {
  closePalette()
  void router.push(path)
}

function openPriority(): void {
  closePalette()
  void router.push('/control')
  const delay = prefersReducedMotion() ? 0 : 460
  window.setTimeout(() => {
    const target = document.getElementById('priority-profiles')
    target?.scrollIntoView({ block: 'start', behavior: prefersReducedMotion() ? 'auto' : 'smooth' })
    target?.focus({ preventScroll: true })
  }, delay)
}

function openEngineFromPalette(): void {
  closePalette()
  const delay = prefersReducedMotion() ? 0 : 460
  window.setTimeout(() => {
    if (!paletteOpen.value) engineOpen.value = true
  }, delay)
}

const goItems = computed<PaletteItem[]>(() =>
  SHELL_PAGES.map((page) => ({
    id: `go-${page.id}`,
    group: '前往',
    label: page.label,
    icon: page.icon,
    run: () => goPage(page.path),
  })),
)

const actionItems = computed<PaletteItem[]>(() => {
  const items: PaletteItem[] = [
    {
      id: 'inspect-track',
      group: '操作',
      label: '巡检全部追更',
      hint: lastInspectionLabel.value,
      icon: 'scan',
      run: () => {
        inspectAllTrackings()
        closePalette()
        void router.push('/track')
      },
    },
    {
      id: 'toggle-downloads',
      group: '操作',
      label: toggleDownloadsLabel.value,
      hint: canToggleDownloads.value ? '全部下载任务' : '没有可操作的任务',
      icon:
        canToggleDownloads.value && toggleDownloadsLabel.value === '暂停全部下载' ? 'pause' : 'play',
      disabled: !canToggleDownloads.value,
      run: () => {
        toggleAllDownloads()
        closePalette()
      },
    },
  ]
  // 优先级方案只有管理员能修改，普通成员不显示管理入口。
  if (isSuperuser.value) {
    items.push({
      id: 'priority',
      group: '操作',
      label: '管理优先级方案',
      hint: '前往控制中心',
      icon: 'filter',
      run: () => openPriority(),
    })
  }
  items.push(
    {
      id: 'toggle-theme',
      group: '操作',
      label: '切换主题',
      hint: theme.value === 'dark' ? '当前：深色' : '当前：浅色',
      icon: 'theme',
      run: () => {
        toggleTheme()
        closePalette()
      },
    },
    {
      id: 'engine',
      group: '操作',
      label: '引擎状态',
      hint: engineStatusLabel.value,
      icon: 'gauge',
      run: () => openEngineFromPalette(),
    },
  )
  return items
})

const inputItems = computed<PaletteItem[]>(() => {
  const rec = recognition.value
  if (!rec || pending.value) return []
  const tracked = findTracked(rec)
  const trackLabel = tracked
    ? tracked.status === 'completed'
      ? '已完结，查看详情'
      : '已在追更，查看进度'
    : '加入追更'
  const trackItem: PaletteItem = {
    id: 'track-result',
    group: '操作',
    label: trackLabel,
    hint: rec.title,
    icon: tracked?.status === 'completed' ? 'check' : tracked ? 'track' : 'plus',
    kb: modEnter,
    run: () => runTrack(rec),
  }
  const searchItem: PaletteItem = {
    id: 'search-result',
    group: '操作',
    label: '搜索片源',
    hint: rec.title,
    icon: 'search',
    kb: '↵',
    run: () => runSearch(rec),
    alt: () => runTrack(rec),
  }
  const candidateItems: PaletteItem[] = rec.titleOnly
    ? rec.candidates.map((candidate) => ({
        id: `candidate-${candidate.id}`,
        group: '候选影片',
        label: candidate.title,
        hint: `${candidate.meta} · ${candidate.en}`,
        poster: POSTER_IMAGES[candidate.ambientId],
        run: () => runCandidate(candidate),
      }))
    : []
  const normalized = debouncedQuery.value.trim().toLowerCase()
  const matchingCommands = actionItems.value.filter(
    (item) => !item.disabled && item.label.toLowerCase().includes(normalized),
  )
  return [searchItem, trackItem, ...candidateItems, ...matchingCommands]
})

const items = computed<PaletteItem[]>(() => {
  if (!query.value.trim()) return [...goItems.value, ...actionItems.value]
  if (pending.value || !recognition.value) return []
  return inputItems.value
})

const grouped = computed<PaletteGroup[]>(() => {
  const groups: PaletteGroup[] = []
  items.value.forEach((item, index) => {
    let group = groups.find((entry) => entry.name === item.group)
    if (!group) {
      group = { name: item.group, items: [] }
      groups.push(group)
    }
    group.items.push({ item, index })
  })
  return groups
})

function moveActive(delta: number): void {
  const list = items.value
  if (!list.length) return
  let next = activeIndex.value
  for (let step = 0; step < list.length; step += 1) {
    next = (next + delta + list.length) % list.length
    if (!list[next]?.disabled) {
      activeIndex.value = next
      return
    }
  }
}

function runItem(item: PaletteItem): void {
  if (item.disabled) return
  item.run()
}

function onPaletteKeydown(event: KeyboardEvent): void {
  if (!paletteOpen.value) return
  if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
    event.preventDefault()
    moveActive(event.key === 'ArrowDown' ? 1 : -1)
    return
  }
  if (event.key !== 'Enter' || event.isComposing) return
  const target = event.target
  const onButton = target instanceof HTMLElement && target.closest('button, a') !== null
  if (onButton && !(event.metaKey || event.ctrlKey)) return
  event.preventDefault()
  if (event.metaKey || event.ctrlKey) {
    const alternate = items.value.find((item) => item.alt && !item.disabled)
    alternate?.alt?.()
    return
  }
  const current = items.value[activeIndex.value]
  if (current && !current.disabled) current.run()
}

function onGlobalKeydown(event: KeyboardEvent): void {
  if (event.isComposing || event.repeat) return
  if ((event.metaKey || event.ctrlKey) && !event.altKey && event.key.toLowerCase() === 'k') {
    event.preventDefault()
    if (paletteOpen.value) {
      paletteOpen.value = false
      return
    }
    engineOpen.value = false
    paletteOpen.value = true
  }
}

function onGlobalPaste(event: ClipboardEvent): void {
  if (paletteOpen.value) return
  const target = event.target
  if (
    target instanceof HTMLElement &&
    target.closest('input, textarea, [contenteditable="true"]')
  ) {
    return
  }
  const firstLine = (event.clipboardData?.getData('text/plain') ?? '').split(/\r?\n/)[0]?.trim() ?? ''
  if (!firstLine || firstLine.length > 400) return
  const text = firstLine
  event.preventDefault()
  engineOpen.value = false
  paletteOpen.value = true
  void nextTick(() => {
    query.value = text
    inputRef.value?.focus({ preventScroll: true })
  })
}

watch(query, (value) => {
  activeIndex.value = 0
  scheduleRecognition(value)
})

watch(debouncedQuery, () => {
  activeIndex.value = 0
})

watch(paletteOpen, (open) => {
  if (open) {
    clearDebounce()
    query.value = ''
    debouncedQuery.value = ''
    pending.value = false
    activeIndex.value = 0
    engineOpen.value = false
  } else {
    clearDebounce()
    pending.value = false
  }
})

watch(active, async (isActive) => {
  if (!isActive) return
  await nextTick()
  inputRef.value?.focus({ preventScroll: true })
})

watch(activeIndex, async () => {
  await nextTick()
  document.getElementById(`cmdk-item-${activeIndex.value}`)?.scrollIntoView({ block: 'nearest' })
})

watch(
  () => items.value.length,
  () => {
    if (activeIndex.value >= items.value.length) activeIndex.value = 0
  },
)

onMounted(() => {
  window.addEventListener('keydown', onGlobalKeydown)
  window.addEventListener('paste', onGlobalPaste)
})

onBeforeUnmount(() => {
  clearDebounce()
  window.removeEventListener('keydown', onGlobalKeydown)
  window.removeEventListener('paste', onGlobalPaste)
})
</script>

<template>
  <Teleport to="#app-overlays">
    <div v-if="rendered" class="ov cmd-ov" :class="{ on: active }">
      <div class="bk0" @click="onBackdrop"></div>
      <section
        ref="dialogRef"
        class="cmdk-panel glass pan"
        role="dialog"
        aria-modal="true"
        aria-label="命令面板"
        tabindex="-1"
        @keydown="onPaletteKeydown"
      >
        <div class="cmdk-input-row">
          <Icon name="search" />
          <input
            ref="inputRef"
            v-model="query"
            class="cmdk-input"
            type="text"
            placeholder="搜索或粘贴片名、种子名，或输入命令"
            aria-label="命令面板输入"
            autocomplete="off"
            autocapitalize="off"
            spellcheck="false"
          />
          <kbd v-if="query" class="cmdk-esc">Esc</kbd>
        </div>

        <div class="cmdk-body">
          <template v-if="!query.trim()">
            <section class="cmdk-group cmdk-samples-group" aria-label="粘贴试试">
              <h2>粘贴试试</h2>
              <div class="cmdk-samples">
                <button
                  v-for="sample in SEED_SAMPLES"
                  :key="sample"
                  type="button"
                  class="cmdk-sample"
                  @click="useSample(sample)"
                >
                  <Icon name="clip" />
                  <span>{{ sample }}</span>
                </button>
              </div>
            </section>
          </template>

          <template v-else>
            <div v-if="pending || !recognition" class="cmdk-pending" role="status">
              <span class="spin" aria-hidden="true"></span>
              正在识别…
            </div>
            <section v-else class="cmdk-recog" aria-label="识别结果">
              <img
                class="cmdk-poster"
                :src="POSTER_IMAGES[recognition.posterAmbientId]"
                alt=""
                crossorigin="anonymous"
              />
              <div class="cmdk-recog-copy">
                <h2 class="cmdk-title">{{ recognition.title }}</h2>
                <p class="cmdk-meta">{{ recognition.titleMeta }}</p>
                <p class="cmdk-raw" aria-label="种子名结构">
                  <template v-for="(segment, index) in recognition.segments" :key="index">
                    <mark
                      v-if="segment.kind !== 'plain'"
                      class="cmdk-seg"
                      :class="segment.kind"
                      :style="{ '--n': segment.order ?? index }"
                    >{{ segment.text }}</mark>
                    <span v-else>{{ segment.text }}</span>
                  </template>
                </p>
                <dl v-if="recognition.fields.length" class="cmdk-fields">
                  <div v-for="field in recognition.fields" :key="field.key" class="cmdk-field">
                    <dt>{{ field.label }}</dt>
                    <dd>{{ field.value }}</dd>
                  </div>
                </dl>
              </div>
            </section>
          </template>

          <section
            v-for="group in grouped"
            :key="group.name"
            class="cmdk-group"
            :aria-label="group.name"
          >
            <h2>{{ group.name }}</h2>
            <div class="cmdk-items">
              <button
                v-for="entry in group.items"
                :id="`cmdk-item-${entry.index}`"
                :key="entry.item.id"
                type="button"
                class="cmdk-item"
                :class="{ on: activeIndex === entry.index, 'is-disabled': entry.item.disabled }"
                :disabled="entry.item.disabled"
                tabindex="-1"
                @mouseenter="activeIndex = entry.index"
                @click="runItem(entry.item)"
              >
                <img
                  v-if="entry.item.poster"
                  class="cmdk-item-poster"
                  :src="entry.item.poster"
                  alt=""
                  crossorigin="anonymous"
                />
                <Icon v-else-if="entry.item.icon" :name="entry.item.icon" />
                <span class="cmdk-item-copy">
                  <b>{{ entry.item.label }}</b>
                  <small v-if="entry.item.hint">{{ entry.item.hint }}</small>
                </span>
                <kbd v-if="entry.item.kb">{{ entry.item.kb }}</kbd>
              </button>
            </div>
          </section>
        </div>

        <footer class="cmdk-foot">
          <span><kbd>↑</kbd><kbd>↓</kbd> 选择</span>
          <span><kbd>↵</kbd> 执行</span>
          <span><kbd>{{ modEnter }}</kbd> 加入追更</span>
          <span><kbd>Esc</kbd> 关闭</span>
        </footer>
      </section>
    </div>
  </Teleport>
</template>
