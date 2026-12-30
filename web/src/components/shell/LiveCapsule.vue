<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import Icon from '../Icon.vue'
import ProgressBar from '../ProgressBar.vue'
import ProgressRing from '../ProgressRing.vue'
import { Glass } from '../../lib/glass'
import { WIDE_IMAGES } from '../../lib/demoAssets'
import { useShell } from '../../stores/shell'

const route = useRoute()
const router = useRouter()
const {
  activeDownloads,
  completion,
  totalSpeedMBps,
  hasCapsuleContent,
  tabsCollapsed,
  formatRemaining,
  formatEpisode,
} = useShell()

const liveRef = ref<HTMLElement | null>(null)
const expanded = ref(false)

const visible = computed(
  () => route.meta.page !== 'transfer' && hasCapsuleContent.value,
)
const primary = computed(() => activeDownloads.value[0] ?? null)
const taskCount = computed(() => activeDownloads.value.length)
const speedLabel = computed(
  () =>
    `${totalSpeedMBps.value.toFixed(1)} MB/s${taskCount.value > 1 ? ` · 共 ${taskCount.value} 个任务` : ''}`,
)

const headerTask = computed(() => completion.value?.task ?? primary.value ?? null)
const headerImage = computed(() =>
  headerTask.value ? WIDE_IMAGES[headerTask.value.ambientId] : '',
)
const headerTitle = computed(() => {
  const task = headerTask.value
  if (!task) return ''
  return `${task.title}${task.episode !== undefined ? ` ${formatEpisode(task.episode)}` : ''}`
})
const headerSub = computed(() => {
  if (completion.value) {
    return completion.value.phase === 'waiting' ? '下载完成，等待入库' : '已入库'
  }
  if (!primary.value) return ''
  if (primary.value.state === 'paused') return '已暂停'
  return speedLabel.value
})
const ringValue = computed(() => primary.value?.progress ?? 0)
const liveAria = computed(() => {
  if (completion.value) return `${headerTitle.value}，${headerSub.value}，展开下载任务`
  return `${headerTitle.value}，${headerSub.value}，当前进度 ${Math.round(ringValue.value)}%，展开下载任务`
})

function toggle(): void {
  if (!visible.value) return
  expanded.value = !expanded.value
  if (expanded.value) tabsCollapsed.value = false
}

function goTransfer(): void {
  expanded.value = false
  void router.push('/transfer')
}

function onDocumentPointerDown(event: PointerEvent): void {
  if (!expanded.value) return
  const target = event.target
  if (target instanceof Node && liveRef.value?.contains(target)) return
  expanded.value = false
}

function onDocumentKeydown(event: KeyboardEvent): void {
  if (event.key === 'Escape' && expanded.value) expanded.value = false
}

watch(visible, async (isVisible) => {
  if (!isVisible) expanded.value = false
  await nextTick()
  Glass.poke(600)
})

watch(expanded, async () => {
  await nextTick()
  Glass.poke(600)
})

watch(
  () => route.fullPath,
  () => {
    expanded.value = false
  },
)

onMounted(() => {
  Glass.add(liveRef.value, 12, 28)
  document.addEventListener('pointerdown', onDocumentPointerDown, true)
  document.addEventListener('keydown', onDocumentKeydown)
})

onBeforeUnmount(() => {
  Glass.remove(liveRef.value)
  document.removeEventListener('pointerdown', onDocumentPointerDown, true)
  document.removeEventListener('keydown', onDocumentKeydown)
})
</script>

<template>
  <section
    ref="liveRef"
    class="live glass"
    :class="{ off: !visible, ex: expanded, pan: expanded }"
    aria-label="下载任务"
  >
    <button
      class="hd"
      type="button"
      :aria-expanded="expanded"
      :aria-label="liveAria"
      :disabled="!visible"
      @click="toggle"
    >
      <img class="th" :src="headerImage" alt="" crossorigin="anonymous" />
      <span class="tx">
        <b>{{ headerTitle }}</b>
        <span class="live-sub">
          <Icon
            v-if="completion"
            class="live-state-icon"
            :name="completion.phase === 'ingested' ? 'check' : 'clock'"
          />
          {{ headerSub }}
        </span>
      </span>
      <Icon
        v-if="completion"
        class="live-state-icon live-state-icon--large"
        :name="completion.phase === 'ingested' ? 'check' : 'clock'"
      />
      <ProgressRing
        v-else
        class="live-ring"
        :value="ringValue"
        label="当前下载进度"
      />
    </button>

    <div class="live-fold" :class="{ on: expanded }" :inert="!expanded">
      <div>
        <div class="bdy">
          <div v-if="activeDownloads.length" class="live-list">
            <div v-for="task in activeDownloads" :key="task.id" class="lr">
              <span class="lr-title">{{ task.title }} {{ formatEpisode(task.episode) }}</span>
              <span class="lr-eta">{{ formatRemaining(task) }}</span>
              <ProgressBar :value="task.progress" :aria-label="`${task.title} 下载进度`" />
            </div>
          </div>
          <p v-else class="live-empty">暂无正在下载的任务</p>
          <button class="live-all" type="button" @click="goTransfer">
            查看全部传输
            <Icon name="right" />
          </button>
        </div>
      </div>
    </div>
  </section>
</template>
