<script setup lang="ts">
import { reactive, ref, watch } from 'vue'
import { errorMessage, extractFieldErrors, mediaServersApi } from '../../api/client'
import type {
  MediaServerCreateRequest,
  MediaServerKind,
  MediaServerPatchRequest,
  MediaServerRecord,
} from '../../api/types'
import AppButton from '../AppButton.vue'
import SegmentedControl from '../SegmentedControl.vue'
import Sheet from '../Sheet.vue'
import TextField from '../TextField.vue'
import ToggleSwitch from '../ToggleSwitch.vue'

const props = defineProps<{
  open: boolean
  server: MediaServerRecord | null
}>()

const emit = defineEmits<{
  'update:open': [value: boolean]
  saved: [server: MediaServerRecord]
}>()

const KIND_OPTIONS = [
  { value: 'emby', label: 'Emby' },
  { value: 'jellyfin', label: 'Jellyfin' },
  { value: 'plex', label: 'Plex' },
]

const SENSITIVE_PLACEHOLDER_EDIT = '不修改就留空'
const SENSITIVE_PLACEHOLDER_CREATE = '可选，留空不保存'
const FIELD_KEYS = new Set(['name', 'kind', 'base_url', 'api_key', 'is_active', 'timeout_secs'])

const name = ref('')
const kind = ref<MediaServerKind>('emby')
const baseUrl = ref('')
const apiKey = ref('')
const isActive = ref(true)
const timeoutSecs = ref('15')

const fieldErrors = reactive<Record<string, string>>({})
const formError = ref('')
const saving = ref(false)

function clearErrors(): void {
  for (const key of Object.keys(fieldErrors)) delete fieldErrors[key]
  formError.value = ''
}

function reset(): void {
  clearErrors()
  const item = props.server
  if (item) {
    name.value = item.name
    kind.value = item.kind
    baseUrl.value = item.base_url
    isActive.value = item.is_active
    timeoutSecs.value = String(item.timeout_secs)
  } else {
    name.value = ''
    kind.value = 'emby'
    baseUrl.value = ''
    isActive.value = true
    timeoutSecs.value = '15'
  }
  apiKey.value = ''
}

watch(
  () => [props.open, props.server] as const,
  ([open]) => {
    if (open) reset()
  },
  { immediate: true },
)

function parseKind(value: string): MediaServerKind {
  if (value === 'plex') return 'plex'
  if (value === 'jellyfin') return 'jellyfin'
  return 'emby'
}

function parseInteger(raw: string): number | null {
  const trimmed = raw.trim()
  if (!/^\d+$/.test(trimmed)) return null
  return Number(trimmed)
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
  if (!mapped) formError.value = errorMessage(error, '媒体服务器没有保存成功')
}

function validateBase(): { nameValue: string; baseValue: string; timeoutValue: number } | null {
  const nameValue = name.value.trim()
  const baseValue = baseUrl.value.trim()
  let valid = true
  if (!nameValue) {
    fieldErrors.name = '填写媒体服务器名称'
    valid = false
  }
  if (!baseValue) {
    fieldErrors.base_url = '填写媒体服务器地址'
    valid = false
  }
  const timeoutValue = parseInteger(timeoutSecs.value)
  if (timeoutValue === null || timeoutValue < 1 || timeoutValue > 120) {
    fieldErrors.timeout_secs = '超时时间为 1 至 120 秒'
    valid = false
  }
  if (!valid || timeoutValue === null) return null
  return { nameValue, baseValue, timeoutValue }
}

function buildCreate(): MediaServerCreateRequest | null {
  const base = validateBase()
  if (!base) return null
  const payload: MediaServerCreateRequest = {
    name: base.nameValue,
    kind: parseKind(kind.value),
    base_url: base.baseValue,
    is_active: isActive.value,
    timeout_secs: base.timeoutValue,
  }
  if (apiKey.value.trim()) payload.api_key = apiKey.value.trim()
  return payload
}

function buildPatch(item: MediaServerRecord): MediaServerPatchRequest | null {
  const base = validateBase()
  if (!base) return null
  const payload: MediaServerPatchRequest = {}
  if (base.nameValue !== item.name) payload.name = base.nameValue
  const kindValue = parseKind(kind.value)
  if (kindValue !== item.kind) payload.kind = kindValue
  if (base.baseValue !== item.base_url) payload.base_url = base.baseValue
  if (base.timeoutValue !== item.timeout_secs) payload.timeout_secs = base.timeoutValue
  if (isActive.value !== item.is_active) payload.is_active = isActive.value
  const keyValue = apiKey.value.trim()
  if (keyValue) payload.api_key = keyValue
  return payload
}

async function save(): Promise<void> {
  if (saving.value) return
  clearErrors()
  const item = props.server
  if (item) {
    const payload = buildPatch(item)
    if (!payload) return
    if (Object.keys(payload).length === 0) {
      emit('update:open', false)
      return
    }
    saving.value = true
    try {
      const saved = await mediaServersApi.update(item.id, payload)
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
    const saved = await mediaServersApi.create(payload)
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
    :ariaLabel="server ? '编辑媒体服务器' : '添加媒体服务器'"
    panel-class="admin-sheet"
    @update:open="(value: boolean) => emit('update:open', value)"
  >
    <h3>{{ server ? '编辑媒体服务器' : '添加媒体服务器' }}</h3>
    <p class="d0">入库完成后可以自动刷新媒体服务器；API Key / Token 会加密保存，列表里只显示脱敏内容。</p>

    <div class="admin-form">
      <div class="admin-form-grid">
        <TextField
          v-model="name"
          label="名称"
          placeholder="例如 客厅 Emby"
          :error="fieldErrors.name"
        />
        <div class="admin-seg-field">
          <span class="field-label">类型</span>
          <SegmentedControl
            :model-value="kind"
            :options="KIND_OPTIONS"
            ariaLabel="媒体服务器类型"
            @update:model-value="(value: string) => (kind = parseKind(value))"
          />
        </div>
        <TextField
          v-model="baseUrl"
          class="field-span"
          label="地址"
          type="url"
          placeholder="http://127.0.0.1:8096"
          :error="fieldErrors.base_url"
        />
        <TextField
          v-model="apiKey"
          class="field-span"
          label="API Key / Token"
          type="password"
          :placeholder="server ? SENSITIVE_PLACEHOLDER_EDIT : SENSITIVE_PLACEHOLDER_CREATE"
          :error="fieldErrors.api_key"
        />
        <TextField
          v-model="timeoutSecs"
          label="超时时间"
          input-mode="numeric"
          suffix="秒"
          :error="fieldErrors.timeout_secs"
        />
      </div>

      <div class="admin-toggle-row">
        <div class="admin-toggle-copy">
          <span>启用媒体服务器</span>
          <small>停用后入库不会自动刷新它</small>
        </div>
        <ToggleSwitch v-model="isActive" ariaLabel="启用媒体服务器" />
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
