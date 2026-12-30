<script setup lang="ts">
import { reactive, ref, watch } from 'vue'
import { errorMessage, extractFieldErrors, watchersApi } from '../../api/client'
import type {
  TransferMode,
  WatcherCreateRequest,
  WatcherPatchRequest,
  WatchDirectoryRecord,
} from '../../api/types'
import AppButton from '../AppButton.vue'
import SegmentedControl from '../SegmentedControl.vue'
import Sheet from '../Sheet.vue'
import TextField from '../TextField.vue'
import ToggleSwitch from '../ToggleSwitch.vue'

const props = defineProps<{
  open: boolean
  watcher: WatchDirectoryRecord | null
}>()

const emit = defineEmits<{
  'update:open': [value: boolean]
  saved: [watcher: WatchDirectoryRecord]
}>()

const MODE_OPTIONS = [
  { value: 'hardlink', label: '硬链接' },
  { value: 'symlink', label: '软链接' },
  { value: 'copy', label: '复制' },
  { value: 'move', label: '移动' },
]

const FIELD_KEYS = new Set([
  'name',
  'source_dir',
  'target_dir',
  'transfer_mode',
  'scrape_nfo',
  'download_artwork',
  'auto_refresh_media_servers',
  'is_active',
])

const name = ref('')
const sourceDir = ref('')
const targetDir = ref('')
const transferMode = ref<TransferMode>('hardlink')
const scrapeNfo = ref(true)
const downloadArtwork = ref(false)
const autoRefresh = ref(true)
const isActive = ref(true)

const fieldErrors = reactive<Record<string, string>>({})
const formError = ref('')
const saving = ref(false)

function clearErrors(): void {
  for (const key of Object.keys(fieldErrors)) delete fieldErrors[key]
  formError.value = ''
}

function reset(): void {
  clearErrors()
  const item = props.watcher
  if (item) {
    name.value = item.name
    sourceDir.value = item.source_dir
    targetDir.value = item.target_dir
    transferMode.value = item.transfer_mode
    scrapeNfo.value = item.scrape_nfo
    downloadArtwork.value = item.download_artwork
    autoRefresh.value = item.auto_refresh_media_servers
    isActive.value = item.is_active
  } else {
    name.value = ''
    sourceDir.value = ''
    targetDir.value = ''
    transferMode.value = 'hardlink'
    scrapeNfo.value = true
    downloadArtwork.value = false
    autoRefresh.value = true
    isActive.value = true
  }
}

watch(
  () => [props.open, props.watcher] as const,
  ([open]) => {
    if (open) reset()
  },
  { immediate: true },
)

function parseMode(value: string): TransferMode {
  if (value === 'symlink') return 'symlink'
  if (value === 'copy') return 'copy'
  if (value === 'move') return 'move'
  return 'hardlink'
}

function applyServerError(error: unknown): void {
  const errors = extractFieldErrors(error)
  let mapped = false
  for (const [key, message] of Object.entries(errors)) {
    if (FIELD_KEYS.has(key)) {
      fieldErrors[key] = message
      mapped = true
    }
  }
  if (!mapped) formError.value = errorMessage(error, '目录监控没有保存成功')
}

function validateBase(): { nameValue: string; sourceValue: string; targetValue: string } | null {
  const nameValue = name.value.trim()
  const sourceValue = sourceDir.value.trim()
  const targetValue = targetDir.value.trim()
  let valid = true
  if (!nameValue) {
    fieldErrors.name = '填写目录监控名称'
    valid = false
  }
  if (!sourceValue) {
    fieldErrors.source_dir = '填写源目录'
    valid = false
  }
  if (!targetValue) {
    fieldErrors.target_dir = '填写目标目录'
    valid = false
  }
  if (!valid) return null
  return { nameValue, sourceValue, targetValue }
}

function buildCreate(): WatcherCreateRequest | null {
  const base = validateBase()
  if (!base) return null
  return {
    name: base.nameValue,
    source_dir: base.sourceValue,
    target_dir: base.targetValue,
    transfer_mode: parseMode(transferMode.value),
    scrape_nfo: scrapeNfo.value,
    download_artwork: downloadArtwork.value,
    auto_refresh_media_servers: autoRefresh.value,
    is_active: isActive.value,
  }
}

function buildPatch(item: WatchDirectoryRecord): WatcherPatchRequest | null {
  const base = validateBase()
  if (!base) return null
  const payload: WatcherPatchRequest = {}
  if (base.nameValue !== item.name) payload.name = base.nameValue
  if (base.sourceValue !== item.source_dir) payload.source_dir = base.sourceValue
  if (base.targetValue !== item.target_dir) payload.target_dir = base.targetValue
  const modeValue = parseMode(transferMode.value)
  if (modeValue !== item.transfer_mode) payload.transfer_mode = modeValue
  if (scrapeNfo.value !== item.scrape_nfo) payload.scrape_nfo = scrapeNfo.value
  if (downloadArtwork.value !== item.download_artwork) {
    payload.download_artwork = downloadArtwork.value
  }
  if (autoRefresh.value !== item.auto_refresh_media_servers) {
    payload.auto_refresh_media_servers = autoRefresh.value
  }
  if (isActive.value !== item.is_active) payload.is_active = isActive.value
  return payload
}

async function save(): Promise<void> {
  if (saving.value) return
  clearErrors()
  const item = props.watcher
  if (item) {
    const payload = buildPatch(item)
    if (!payload) return
    if (Object.keys(payload).length === 0) {
      emit('update:open', false)
      return
    }
    saving.value = true
    try {
      const saved = await watchersApi.update(item.id, payload)
      emit('saved', saved)
      emit('update:open', false)
    } catch (error) {
      applyServerError(error)
    } finally {
      saving.value = false
    }
    return
  }
  const payload = buildCreate()
  if (!payload) return
  saving.value = true
  try {
    const saved = await watchersApi.create(payload)
    emit('saved', saved)
    emit('update:open', false)
  } catch (error) {
    applyServerError(error)
  } finally {
    saving.value = false
  }
}

function cancel(): void {
  if (saving.value) return
  emit('update:open', false)
}
</script>

<template>
  <Sheet
    :open="open"
    :ariaLabel="watcher ? '编辑目录监控' : '添加目录监控'"
    panel-class="admin-sheet"
    @update:open="(value: boolean) => emit('update:open', value)"
  >
    <h3>{{ watcher ? '编辑目录监控' : '添加目录监控' }}</h3>
    <p class="d0">监控源目录里的新文件，按整理方式转移到目标目录并入库。</p>

    <div class="admin-form">
      <div class="admin-form-grid">
        <TextField
          v-model="name"
          class="field-span"
          label="名称"
          placeholder="例如 电影下载目录"
          :error="fieldErrors.name"
        />
        <TextField
          v-model="sourceDir"
          class="field-span"
          label="源目录"
          placeholder="/downloads/incoming"
          :error="fieldErrors.source_dir"
        />
        <TextField
          v-model="targetDir"
          class="field-span"
          label="目标目录"
          placeholder="/media/movies"
          :error="fieldErrors.target_dir"
        />
        <div class="admin-seg-field field-span">
          <span class="field-label">整理方式</span>
          <SegmentedControl
            :model-value="transferMode"
            :options="MODE_OPTIONS"
            ariaLabel="整理方式"
            @update:model-value="(value: string) => (transferMode = parseMode(value))"
          />
        </div>
      </div>

      <div class="admin-toggle-row">
        <div class="admin-toggle-copy">
          <span>写入 NFO</span>
          <small>入库时生成影片信息文件</small>
        </div>
        <ToggleSwitch v-model="scrapeNfo" ariaLabel="写入 NFO" />
      </div>

      <div class="admin-toggle-row">
        <div class="admin-toggle-copy">
          <span>下载封面与背景图</span>
          <small>入库时顺带保存海报和横图</small>
        </div>
        <ToggleSwitch v-model="downloadArtwork" ariaLabel="下载封面与背景图" />
      </div>

      <div class="admin-toggle-row">
        <div class="admin-toggle-copy">
          <span>入库后刷新媒体服务器</span>
          <small>通知已启用的 Plex / Emby / Jellyfin</small>
        </div>
        <ToggleSwitch v-model="autoRefresh" ariaLabel="入库后刷新媒体服务器" />
      </div>

      <div class="admin-toggle-row">
        <div class="admin-toggle-copy">
          <span>启用目录监控</span>
          <small>停用后不会监听这个目录</small>
        </div>
        <ToggleSwitch v-model="isActive" ariaLabel="启用目录监控" />
      </div>
    </div>

    <template #footer>
      <span class="pf-editor-error" role="alert">{{ formError }}</span>
      <AppButton label="取消" variant="sec" :disabled="saving" @click="cancel" />
      <AppButton
        label="保存"
        variant="pri"
        :state="saving ? 'loading' : 'idle'"
        loading-text="保存中…"
        @click="save"
      />
    </template>
  </Sheet>
</template>
