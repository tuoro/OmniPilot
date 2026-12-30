<script setup lang="ts">
import { reactive, ref, watch } from 'vue'
import { errorMessage, extractFieldErrors, downloadersApi } from '../../api/client'
import type {
  DownloaderCreateRequest,
  DownloaderKind,
  DownloaderPatchRequest,
  DownloaderRecord,
} from '../../api/types'
import AppButton from '../AppButton.vue'
import SegmentedControl from '../SegmentedControl.vue'
import Sheet from '../Sheet.vue'
import TextField from '../TextField.vue'
import ToggleSwitch from '../ToggleSwitch.vue'

const props = defineProps<{
  open: boolean
  downloader: DownloaderRecord | null
}>()

const emit = defineEmits<{
  'update:open': [value: boolean]
  saved: [downloader: DownloaderRecord]
}>()

const KIND_OPTIONS = [
  { value: 'qbittorrent', label: 'qBittorrent' },
  { value: 'transmission', label: 'Transmission' },
]

const SENSITIVE_PLACEHOLDER_EDIT = '不修改就留空'
const SENSITIVE_PLACEHOLDER_CREATE = '可选，留空不保存'
const FIELD_KEYS = new Set([
  'name',
  'kind',
  'base_url',
  'username',
  'password',
  'default_save_path',
  'default_category',
  'default_tags',
  'is_default',
  'is_active',
  'timeout_secs',
])

const name = ref('')
const kind = ref<DownloaderKind>('qbittorrent')
const baseUrl = ref('')
const username = ref('')
const password = ref('')
const defaultSavePath = ref('')
const defaultCategory = ref('')
const defaultTags = ref('')
const isDefault = ref(false)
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
  const item = props.downloader
  if (item) {
    name.value = item.name
    kind.value = item.kind
    baseUrl.value = item.base_url
    username.value = item.username ?? ''
    defaultSavePath.value = item.default_save_path ?? ''
    defaultCategory.value = item.default_category ?? ''
    defaultTags.value = item.default_tags.join(', ')
    isDefault.value = item.is_default
    isActive.value = item.is_active
    timeoutSecs.value = String(item.timeout_secs)
  } else {
    name.value = ''
    kind.value = 'qbittorrent'
    baseUrl.value = ''
    username.value = ''
    defaultSavePath.value = ''
    defaultCategory.value = ''
    defaultTags.value = ''
    isDefault.value = false
    isActive.value = true
    timeoutSecs.value = '15'
  }
  password.value = ''
}

watch(
  () => [props.open, props.downloader] as const,
  ([open]) => {
    if (open) reset()
  },
  { immediate: true },
)

function parseKind(value: string): DownloaderKind {
  return value === 'transmission' ? 'transmission' : 'qbittorrent'
}

function parseTags(raw: string): string[] {
  return raw
    .split(/[,，]/)
    .map((item) => item.trim())
    .filter((item) => item.length > 0)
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
  if (!mapped) formError.value = errorMessage(error, '下载器没有保存成功')
}

function validateBase(): { nameValue: string; baseValue: string; timeoutValue: number } | null {
  const nameValue = name.value.trim()
  const baseValue = baseUrl.value.trim()
  let valid = true
  if (!nameValue) {
    fieldErrors.name = '填写下载器名称'
    valid = false
  }
  if (!baseValue) {
    fieldErrors.base_url = '填写下载器地址'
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

function buildCreate(): DownloaderCreateRequest | null {
  const base = validateBase()
  if (!base) return null
  const payload: DownloaderCreateRequest = {
    name: base.nameValue,
    kind: parseKind(kind.value),
    base_url: base.baseValue,
    is_default: isDefault.value,
    is_active: isActive.value,
    timeout_secs: base.timeoutValue,
  }
  if (username.value.trim()) payload.username = username.value.trim()
  if (password.value.trim()) payload.password = password.value.trim()
  if (defaultSavePath.value.trim()) payload.default_save_path = defaultSavePath.value.trim()
  if (defaultCategory.value.trim()) payload.default_category = defaultCategory.value.trim()
  const tags = parseTags(defaultTags.value)
  if (tags.length > 0) payload.default_tags = tags
  return payload
}

function buildPatch(item: DownloaderRecord): DownloaderPatchRequest | null {
  const base = validateBase()
  if (!base) return null
  const payload: DownloaderPatchRequest = {}
  if (base.nameValue !== item.name) payload.name = base.nameValue
  const kindValue = parseKind(kind.value)
  if (kindValue !== item.kind) payload.kind = kindValue
  if (base.baseValue !== item.base_url) payload.base_url = base.baseValue
  if (base.timeoutValue !== item.timeout_secs) payload.timeout_secs = base.timeoutValue
  if (username.value.trim() !== (item.username ?? '')) {
    payload.username = username.value.trim() || null
  }
  if (defaultSavePath.value.trim() !== (item.default_save_path ?? '')) {
    payload.default_save_path = defaultSavePath.value.trim() || null
  }
  if (defaultCategory.value.trim() !== (item.default_category ?? '')) {
    payload.default_category = defaultCategory.value.trim() || null
  }
  const tags = parseTags(defaultTags.value)
  if (tags.join('\u0000') !== item.default_tags.join('\u0000')) payload.default_tags = tags
  if (isDefault.value !== item.is_default) payload.is_default = isDefault.value
  if (isActive.value !== item.is_active) payload.is_active = isActive.value
  const passwordValue = password.value.trim()
  if (passwordValue) payload.password = passwordValue
  return payload
}

async function save(): Promise<void> {
  if (saving.value) return
  clearErrors()
  const item = props.downloader
  if (item) {
    const payload = buildPatch(item)
    if (!payload) return
    if (Object.keys(payload).length === 0) {
      emit('update:open', false)
      return
    }
    saving.value = true
    try {
      const saved = await downloadersApi.update(item.id, payload)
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
    const saved = await downloadersApi.create(payload)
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
    :ariaLabel="downloader ? '编辑下载器' : '添加下载器'"
    panel-class="admin-sheet"
    @update:open="(value: boolean) => emit('update:open', value)"
  >
    <h3>{{ downloader ? '编辑下载器' : '添加下载器' }}</h3>
    <p class="d0">下载器用于接收推送的种子任务；密码会加密保存，列表里只显示脱敏内容。</p>

    <div class="admin-form">
      <div class="admin-form-grid">
        <TextField v-model="name" label="名称" placeholder="例如 家里的 qB" :error="fieldErrors.name" />
        <div class="admin-seg-field">
          <span class="field-label">类型</span>
          <SegmentedControl
            :model-value="kind"
            :options="KIND_OPTIONS"
            ariaLabel="下载器类型"
            @update:model-value="(value: string) => (kind = parseKind(value))"
          />
        </div>
        <TextField
          v-model="baseUrl"
          class="field-span"
          label="地址"
          type="url"
          placeholder="http://127.0.0.1:8080"
          :error="fieldErrors.base_url"
        />
        <TextField
          v-model="username"
          label="用户名"
          placeholder="可选"
          :error="fieldErrors.username"
        />
        <TextField
          v-model="password"
          label="密码"
          type="password"
          :placeholder="downloader ? SENSITIVE_PLACEHOLDER_EDIT : SENSITIVE_PLACEHOLDER_CREATE"
          :error="fieldErrors.password"
        />
        <TextField
          v-model="defaultSavePath"
          label="默认保存路径"
          placeholder="可选"
          :error="fieldErrors.default_save_path"
        />
        <TextField
          v-model="defaultCategory"
          label="默认分类"
          placeholder="可选"
          :error="fieldErrors.default_category"
        />
        <TextField
          v-model="defaultTags"
          class="field-span"
          label="默认标签"
          placeholder="用逗号分隔，可选"
          :error="fieldErrors.default_tags"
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
          <span>设为默认下载器</span>
          <small>全局至多一个默认下载器</small>
        </div>
        <ToggleSwitch v-model="isDefault" ariaLabel="设为默认下载器" />
      </div>

      <div class="admin-toggle-row">
        <div class="admin-toggle-copy">
          <span>启用下载器</span>
          <small>停用后不能推送任务</small>
        </div>
        <ToggleSwitch v-model="isActive" ariaLabel="启用下载器" />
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
