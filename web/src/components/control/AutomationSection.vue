<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref } from 'vue'
import { errorMessage, isApiError, modulesApi } from '../../api/client'
import type { ModuleView } from '../../api/types'
import {
  MODULE_INTERVAL_CHOICES,
  moduleIntervalOptions,
  moduleMeta,
  moduleSummaryText,
  sortModules,
} from '../../lib/control'
import { formatDateTimeSeconds, formatInterval } from '../../lib/format'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Icon from '../Icon.vue'
import Popover from '../Popover.vue'
import ToggleSwitch from '../ToggleSwitch.vue'
import NotificationChannelsSheet from './NotificationChannelsSheet.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'

const modules = ref<ModuleView[]>([])
const loaded = ref(false)
const loading = ref(false)
const loadError = ref<string | null>(null)
const toggling = reactive(new Set<string>())
const running = reactive(new Set<string>())
const busyIds = reactive(new Set<string>())
const cardErrors = reactive<Record<string, string>>({})
const channelsOpen = ref(false)

const state = computed<ListState>(() => {
  if (!loaded.value) return loadError.value ? 'error' : 'loading'
  return modules.value.length === 0 ? 'empty' : 'ready'
})

const summaryMap = computed(
  () =>
    new Map(
      modules.value.map((module) => [
        module.id,
        moduleSummaryText(module.id, module.last_summary, module.last_status),
      ]),
    ),
)

async function loadModules(): Promise<void> {
  if (loading.value) return
  loading.value = true
  if (!loaded.value) loadError.value = null
  try {
    const page = await modulesApi.list({ page: 1, page_size: 50 })
    modules.value = sortModules(page.items)
    loaded.value = true
    loadError.value = null
  } catch (error) {
    loadError.value = errorMessage(error, '自动化模块没有加载出来')
  } finally {
    loading.value = false
  }
}

function replaceModule(updated: ModuleView): void {
  const exists = modules.value.some((entry) => entry.id === updated.id)
  const next = exists
    ? modules.value.map((entry) => (entry.id === updated.id ? updated : entry))
    : [...modules.value, updated]
  modules.value = sortModules(next)
}

async function toggleModule(module: ModuleView, next: boolean): Promise<void> {
  if (toggling.has(module.id)) return
  const previous = module.enabled
  module.enabled = next
  toggling.add(module.id)
  delete cardErrors[module.id]
  try {
    const updated = await modulesApi.update(module.id, { enabled: next })
    replaceModule(updated)
  } catch (error) {
    module.enabled = previous
    cardErrors[module.id] = errorMessage(error, '模块开关没有保存')
  } finally {
    toggling.delete(module.id)
  }
}

async function runModule(module: ModuleView): Promise<void> {
  if (running.has(module.id)) return
  running.add(module.id)
  busyIds.delete(module.id)
  delete cardErrors[module.id]
  try {
    const result = await modulesApi.run(module.id)
    replaceModule(result.module)
    busyIds.delete(module.id)
  } catch (error) {
    if (isApiError(error) && error.status === 409 && error.code === 'module_busy') {
      busyIds.add(module.id)
    } else {
      cardErrors[module.id] = errorMessage(error, '模块没有运行起来')
    }
  } finally {
    running.delete(module.id)
  }
}

function lastRunText(module: ModuleView): string {
  return module.last_run_at === null
    ? '还没有运行过'
    : `上次运行 ${formatDateTimeSeconds(module.last_run_at)}`
}

/* ---------- 运行间隔 ---------- */

const intervalModuleId = ref<string | null>(null)
const intervalOpen = ref(false)
const intervalAnchor = ref<HTMLElement | null>(null)
const intervalModule = computed(
  () => modules.value.find((module) => module.id === intervalModuleId.value) ?? null,
)

const intervalOptions = computed(() => {
  const current = intervalModule.value?.interval_secs
  const values =
    current === undefined ? [...MODULE_INTERVAL_CHOICES] : moduleIntervalOptions(current)
  return values.map((value) => ({ value, label: formatInterval(value) }))
})

function closeIntervalMenu(): void {
  intervalOpen.value = false
}

function onIntervalOpen(open: boolean): void {
  if (!open) closeIntervalMenu()
}

function openIntervalMenu(module: ModuleView, event: MouseEvent): void {
  const target = event.currentTarget
  if (!(target instanceof HTMLElement)) return
  if (intervalOpen.value && intervalModuleId.value === module.id) {
    closeIntervalMenu()
    return
  }
  intervalAnchor.value = target
  intervalModuleId.value = module.id
  intervalOpen.value = true
}

async function saveInterval(module: ModuleView, seconds: number): Promise<void> {
  delete cardErrors[module.id]
  try {
    const updated = await modulesApi.update(module.id, { interval_secs: seconds })
    replaceModule(updated)
  } catch (error) {
    cardErrors[module.id] = errorMessage(error, '运行间隔没有保存')
  }
}

function pickInterval(seconds: number): void {
  const target = intervalModule.value
  closeIntervalMenu()
  if (!target || target.interval_secs === seconds) return
  void saveInterval(target, seconds)
}

onMounted(() => {
  void loadModules()
})

onBeforeUnmount(() => {
  closeIntervalMenu()
})
</script>

<template>
  <section class="sct control-automation" aria-labelledby="control-automation-title">
    <div class="sh">
      <h2 id="control-automation-title">自动化</h2>
      <span class="s">关闭的模块不占用内存</span>
    </div>

    <AsyncState
      :state="state"
      loading-title="正在加载自动化模块"
      error-title="自动化模块没有加载出来"
      :error-message="loadError ?? undefined"
      :retrying="loading"
      empty-title="还没有自动化模块"
      skeleton="cards"
      :rows="5"
      @retry="loadModules"
    >
      <div class="module-grid">
        <article
          v-for="module in modules"
          :key="module.id"
          class="module-card"
          :class="{ on: module.enabled }"
        >
          <div class="module-top">
            <span class="module-icon" aria-hidden="true">
              <Icon :name="moduleMeta(module.id).icon" />
            </span>
            <ToggleSwitch
              :model-value="module.enabled"
              :ariaLabel="moduleMeta(module.id).name"
              :disabled="toggling.has(module.id)"
              @update:model-value="(next: boolean) => toggleModule(module, next)"
            />
          </div>

          <h3 class="module-name">{{ moduleMeta(module.id).name }}</h3>

          <div class="module-text">
            <template v-if="module.enabled">
              <p
                class="module-summary"
                :class="{ warn: summaryMap.get(module.id)?.warn }"
                :title="summaryMap.get(module.id)?.title || undefined"
              >
                {{ summaryMap.get(module.id)?.text }}
              </p>
              <p class="module-last t3">{{ lastRunText(module) }}</p>
            </template>
            <p v-else class="module-desc t2">{{ moduleMeta(module.id).description }}</p>
          </div>

          <p v-if="cardErrors[module.id]" class="control-inline-error module-error" role="alert">
            {{ cardErrors[module.id] }}
          </p>

          <div class="module-foot">
            <AppButton
              :label="busyIds.has(module.id) ? '正在运行' : '立即运行'"
              variant="sec"
              size="xs"
              :state="running.has(module.id) ? 'loading' : 'idle'"
              loading-text="运行中…"
              @click="runModule(module)"
            />
            <button
              v-if="module.id === 'notifications'"
              type="button"
              class="ib module-arrow"
              aria-label="打开通知渠道"
              @click="channelsOpen = true"
            >
              <Icon name="right" />
            </button>
            <span v-else-if="module.id === 'media_refresh'" class="module-fixed t3">
              入库后触发
            </span>
            <button
              v-else
              type="button"
              class="module-interval"
              :aria-haspopup="true"
              :aria-expanded="intervalOpen && intervalModuleId === module.id ? 'true' : 'false'"
              @click="openIntervalMenu(module, $event)"
            >
              {{ formatInterval(module.interval_secs) }}
            </button>
          </div>
        </article>
      </div>
    </AsyncState>

    <Popover
      :open="intervalOpen"
      :anchor="intervalAnchor"
      :ariaLabel="intervalModule ? `${moduleMeta(intervalModule.id).name}的运行间隔` : '运行间隔'"
      :width="220"
      @update:open="onIntervalOpen"
    >
      <button
        v-for="option in intervalOptions"
        :key="option.value"
        type="button"
        class="pop-item"
        @click="pickInterval(option.value)"
      >
        <span>{{ option.label }}</span>
        <Icon
          v-if="intervalModule && intervalModule.interval_secs === option.value"
          name="check"
        />
      </button>
    </Popover>

    <NotificationChannelsSheet v-model:open="channelsOpen" />
  </section>
</template>
