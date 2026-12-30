<script setup lang="ts">
import { computed } from 'vue'
import Icon from '../Icon.vue'
import Popover from '../Popover.vue'
import { formatNumber } from '../../lib/format'
import { useShell } from '../../stores/shell'
import { useAuth } from '../../stores/auth'
import { useTheme } from '../../stores/theme'

defineProps<{
  open: boolean
  anchor: HTMLElement | null
}>()

const emit = defineEmits<{
  'update:open': [value: boolean]
}>()

const { formatUptime } = useShell()
const {
  engineOnline,
  engineStatusLabel,
  engineVersion,
  residentMemoryMb,
  uptimeSeconds,
  user,
  userInitial,
  userRoleLabel,
  checkEngineHealth,
  logout,
} = useAuth()
const { theme, toggleTheme } = useTheme()

interface MetricRow {
  label: string
  value: string
}

const metricRows = computed<MetricRow[]>(() => {
  const rows: MetricRow[] = []
  if (residentMemoryMb.value !== null && Number.isFinite(residentMemoryMb.value)) {
    rows.push({ label: '常驻内存', value: `${formatNumber(residentMemoryMb.value)} MB` })
  }
  if (uptimeSeconds.value !== null && Number.isFinite(uptimeSeconds.value)) {
    rows.push({ label: '连续运行', value: formatUptime(uptimeSeconds.value) })
  }
  return rows
})

const versionLabel = computed(() =>
  engineVersion.value ? `OmniPilot 引擎 · v${engineVersion.value}` : 'OmniPilot 引擎',
)

function closePopover(): void {
  emit('update:open', false)
}

function onToggleTheme(): void {
  toggleTheme()
  closePopover()
}

function onSignOut(): void {
  closePopover()
  void logout()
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
          <span>{{ versionLabel }}</span>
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

      <hr />

      <div class="eng-user">
        <span class="eng-user-avatar" aria-hidden="true">{{ userInitial }}</span>
        <div class="eng-user-copy">
          <b>{{ user?.name ?? '未登录' }}</b>
          <span>{{ userRoleLabel }}</span>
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
