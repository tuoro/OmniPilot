<script setup lang="ts">
import { computed } from 'vue'
import Icon from '../Icon.vue'
import Popover from '../Popover.vue'
import { formatNumber } from '../../lib/format'
import { useShell } from '../../stores/shell'
import { useTheme } from '../../stores/theme'

defineProps<{
  open: boolean
  anchor: HTMLElement | null
}>()

const emit = defineEmits<{
  'update:open': [value: boolean]
}>()

const {
  engineOnline,
  engineStatusLabel,
  engineVersion,
  engineMetrics,
  currentUser,
  activeDownloads,
  activeTracked,
  checkEngineHealth,
  formatUptime,
  signOut,
} = useShell()
const { theme, toggleTheme } = useTheme()

interface MetricRow {
  label: string
  value: string
}

const metricRows = computed<MetricRow[]>(() => {
  const metrics = engineMetrics.value
  if (!metrics) return []
  const rows: MetricRow[] = []
  if (typeof metrics.residentMemoryMb === 'number' && Number.isFinite(metrics.residentMemoryMb)) {
    rows.push({ label: '常驻内存', value: `${formatNumber(metrics.residentMemoryMb)} MB` })
  }
  if (typeof metrics.recognitionSpeed === 'number' && Number.isFinite(metrics.recognitionSpeed)) {
    rows.push({ label: '识别速度', value: `${formatNumber(metrics.recognitionSpeed)} 条/秒` })
  }
  if (typeof metrics.uptimeSeconds === 'number' && Number.isFinite(metrics.uptimeSeconds)) {
    rows.push({ label: '连续运行', value: formatUptime(metrics.uptimeSeconds) })
  }
  return rows
})

function closePopover(): void {
  emit('update:open', false)
}

function onToggleTheme(): void {
  toggleTheme()
  closePopover()
}

function onSignOut(): void {
  closePopover()
  signOut()
}

function onCheckEngine(): void {
  void checkEngineHealth()
}

const themeHint = computed(() => (theme.value === 'dark' ? '当前：深色' : '当前：浅色'))
</script>

<template>
  <Popover
    :open="open"
    :anchor="anchor"
    ariaLabel="引擎状态"
    :width="320"
    @update:open="emit('update:open', $event)"
  >
    <div class="eng">
      <header class="eng-head">
        <span class="eng-dot" :class="{ warn: engineOnline === false }" aria-hidden="true"></span>
        <div class="eng-title">
          <b>{{ engineStatusLabel }}</b>
          <span>OmniPilot 引擎 · v{{ engineVersion }}</span>
        </div>
        <button
          class="eng-check"
          type="button"
          role="menuitem"
          :disabled="engineOnline === null"
          @click="onCheckEngine"
        >
          {{ engineOnline === null ? '检查中' : '检查连接' }}
        </button>
      </header>

      <div v-if="metricRows.length" class="eng-metrics">
        <div v-for="row in metricRows" :key="row.label" class="eng-metric">
          <span>{{ row.label }}</span>
          <b>{{ row.value }}</b>
        </div>
      </div>

      <div class="eng-tasks">
        <div class="eng-row">
          <span>后台任务</span>
          <b>{{ activeDownloads.length }} 个下载 · {{ activeTracked.length }} 个追更</b>
        </div>
      </div>

      <hr />

      <div class="eng-user">
        <span class="eng-user-avatar" aria-hidden="true">{{ currentUser.initial }}</span>
        <div class="eng-user-copy">
          <b>{{ currentUser.name }}</b>
          <span>{{ currentUser.role }}</span>
        </div>
      </div>

      <hr />

      <button class="pop-item eng-item" type="button" role="menuitem" @click="onToggleTheme">
        <span><Icon name="theme" /> 切换主题</span>
        <small>{{ themeHint }}</small>
      </button>
      <button
        class="pop-item eng-item eng-logout"
        type="button"
        role="menuitem"
        @click="onSignOut"
      >
        <span><Icon name="undo" /> 退出登录</span>
        <small>所有设备都会退出</small>
      </button>
    </div>
  </Popover>
</template>
