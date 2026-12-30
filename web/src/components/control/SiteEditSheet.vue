<script setup lang="ts">
import { reactive, ref, watch } from 'vue'
import { errorMessage, extractFieldErrors, isApiError, sitesApi } from '../../api/client'
import type { SiteCreateRequest, SitePatchRequest, SiteRecord } from '../../api/types'
import { isRedactedText } from '../../lib/admin'
import AppButton from '../AppButton.vue'
import Sheet from '../Sheet.vue'
import TextField from '../TextField.vue'
import ToggleSwitch from '../ToggleSwitch.vue'

const props = defineProps<{
  open: boolean
  site: SiteRecord | null
}>()

const emit = defineEmits<{
  'update:open': [value: boolean]
  saved: [site: SiteRecord]
}>()

const SENSITIVE_PLACEHOLDER_EDIT = '不修改就留空'
const SENSITIVE_PLACEHOLDER_CREATE = '可选，留空不保存'
const FIELD_KEYS = new Set([
  'name',
  'domain',
  'url',
  'priority',
  'timeout',
  'ua',
  'filter',
  'cookie',
  'apikey',
  'token',
  'rss',
])

const name = ref('')
const domain = ref('')
const url = ref('')
const priority = ref('1')
const timeout = ref('15')
const ua = ref('')
const filter = ref('')
const cookie = ref('')
const apikey = ref('')
const token = ref('')
const rss = ref('')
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
  const site = props.site
  if (site) {
    name.value = site.name
    domain.value = site.domain
    url.value = isRedactedText(site.url) ? '' : site.url
    priority.value = String(site.priority)
    timeout.value = String(site.timeout)
    ua.value = site.ua ?? ''
    filter.value = site.filter ?? ''
    isActive.value = site.is_active
  } else {
    name.value = ''
    domain.value = ''
    url.value = ''
    priority.value = '1'
    timeout.value = '15'
    ua.value = ''
    filter.value = ''
    isActive.value = true
  }
  cookie.value = ''
  apikey.value = ''
  token.value = ''
  rss.value = ''
}

watch(
  () => [props.open, props.site] as const,
  ([open]) => {
    if (open) reset()
  },
  { immediate: true },
)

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
  if (!mapped) {
    formError.value = errorMessage(error, '站点没有保存成功')
  } else if (isApiError(error) && error.message.trim()) {
    formError.value = ''
  }
}

function buildCreate(): SiteCreateRequest | null {
  const nameValue = name.value.trim()
  const domainValue = domain.value.trim()
  const urlValue = url.value.trim()
  let valid = true
  if (!nameValue) {
    fieldErrors.name = '填写站点名称'
    valid = false
  }
  if (!domainValue) {
    fieldErrors.domain = '填写站点域名'
    valid = false
  }
  if (!urlValue) {
    fieldErrors.url = '填写站点地址'
    valid = false
  }
  const priorityValue = parseInteger(priority.value)
  if (priorityValue === null || priorityValue > 10_000) {
    fieldErrors.priority = '优先级为 0 至 10000 的整数'
    valid = false
  }
  const timeoutValue = parseInteger(timeout.value)
  if (timeoutValue === null || timeoutValue < 3 || timeoutValue > 60) {
    fieldErrors.timeout = '超时时间为 3 至 60 秒'
    valid = false
  }
  if (!valid || priorityValue === null || timeoutValue === null) return null
  const payload: SiteCreateRequest = {
    name: nameValue,
    domain: domainValue,
    url: urlValue,
    priority: priorityValue,
    timeout: timeoutValue,
    is_active: isActive.value,
  }
  if (ua.value.trim()) payload.ua = ua.value.trim()
  if (filter.value.trim()) payload.filter = filter.value.trim()
  if (cookie.value.trim()) payload.cookie = cookie.value.trim()
  if (apikey.value.trim()) payload.apikey = apikey.value.trim()
  if (token.value.trim()) payload.token = token.value.trim()
  if (rss.value.trim()) payload.rss = rss.value.trim()
  return payload
}

function buildPatch(site: SiteRecord): SitePatchRequest | null {
  const payload: SitePatchRequest = {}
  let valid = true
  const nameValue = name.value.trim()
  if (!nameValue) {
    fieldErrors.name = '填写站点名称'
    valid = false
  } else if (nameValue !== site.name) {
    payload.name = nameValue
  }
  const domainValue = domain.value.trim()
  if (!domainValue) {
    fieldErrors.domain = '填写站点域名'
    valid = false
  } else if (domainValue !== site.domain) {
    payload.domain = domainValue
  }
  const urlValue = url.value.trim()
  if (!urlValue) {
    // 后端对 URL 里的凭据做脱敏；旧值是脱敏串时留空表示不改，绝不回传 REDACTED。
    if (!isRedactedText(site.url)) {
      fieldErrors.url = '填写站点地址'
      valid = false
    }
  } else if (urlValue !== site.url) {
    payload.url = urlValue
  }
  const priorityValue = parseInteger(priority.value)
  if (priorityValue === null || priorityValue > 10_000) {
    fieldErrors.priority = '优先级为 0 至 10000 的整数'
    valid = false
  } else if (priorityValue !== site.priority) {
    payload.priority = priorityValue
  }
  const timeoutValue = parseInteger(timeout.value)
  if (timeoutValue === null || timeoutValue < 3 || timeoutValue > 60) {
    fieldErrors.timeout = '超时时间为 3 至 60 秒'
    valid = false
  } else if (timeoutValue !== site.timeout) {
    payload.timeout = timeoutValue
  }
  if (!valid) return null
  if (ua.value.trim() !== (site.ua ?? '')) payload.ua = ua.value.trim() || null
  if (filter.value.trim() !== (site.filter ?? '')) payload.filter = filter.value.trim() || null
  if (isActive.value !== site.is_active) payload.is_active = isActive.value
  const cookieValue = cookie.value.trim()
  if (cookieValue) payload.cookie = cookieValue
  const apikeyValue = apikey.value.trim()
  if (apikeyValue) payload.apikey = apikeyValue
  const tokenValue = token.value.trim()
  if (tokenValue) payload.token = tokenValue
  const rssValue = rss.value.trim()
  if (rssValue) payload.rss = rssValue
  return payload
}

async function save(): Promise<void> {
  if (saving.value) return
  clearErrors()
  const site = props.site
  const payload = site ? buildPatch(site) : buildCreate()
  if (!payload) return
  if (site && Object.keys(payload).length === 0) {
    emit('update:open', false)
    return
  }
  saving.value = true
  try {
    const saved = site
      ? await sitesApi.update(site.id, payload as SitePatchRequest)
      : await sitesApi.create(payload as SiteCreateRequest)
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
    :ariaLabel="site ? '编辑站点' : '添加站点'"
    panel-class="admin-sheet"
    @update:open="(value: boolean) => emit('update:open', value)"
  >
    <h3>{{ site ? '编辑站点' : '添加站点' }}</h3>
    <p class="d0">站点用于搜索片源；Cookie、API Key 等凭据会加密保存，列表里只显示脱敏内容。</p>

    <div class="admin-form">
      <div class="admin-form-grid">
        <TextField v-model="name" label="名称" placeholder="例如 馒头" :error="fieldErrors.name" />
        <TextField
          v-model="domain"
          label="域名"
          placeholder="例如 m-team.io"
          :error="fieldErrors.domain"
        />
        <TextField
          v-model="url"
          class="field-span"
          label="站点地址"
          type="url"
          :placeholder="site && isRedactedText(site.url) ? '不修改就留空' : 'https://example.com'"
          :error="fieldErrors.url"
        />
        <TextField
          v-model="priority"
          label="优先级"
          input-mode="numeric"
          suffix="越小越靠前"
          :error="fieldErrors.priority"
        />
        <TextField
          v-model="timeout"
          label="超时时间"
          input-mode="numeric"
          suffix="秒"
          :error="fieldErrors.timeout"
        />
        <TextField
          v-model="ua"
          class="field-span"
          label="User-Agent"
          placeholder="可选，留空使用默认 UA"
          :error="fieldErrors.ua"
        />
        <TextField
          v-model="filter"
          class="field-span"
          label="过滤规则"
          placeholder="可选，例如 4K|HDR"
          :error="fieldErrors.filter"
        />
        <TextField
          v-model="cookie"
          class="field-span"
          label="Cookie"
          type="password"
          :placeholder="site ? SENSITIVE_PLACEHOLDER_EDIT : SENSITIVE_PLACEHOLDER_CREATE"
          :error="fieldErrors.cookie"
        />
        <TextField
          v-model="apikey"
          label="API Key"
          type="password"
          :placeholder="site ? SENSITIVE_PLACEHOLDER_EDIT : SENSITIVE_PLACEHOLDER_CREATE"
          :error="fieldErrors.apikey"
        />
        <TextField
          v-model="token"
          label="Token"
          type="password"
          :placeholder="site ? SENSITIVE_PLACEHOLDER_EDIT : SENSITIVE_PLACEHOLDER_CREATE"
          :error="fieldErrors.token"
        />
        <TextField
          v-model="rss"
          class="field-span"
          label="RSS 地址"
          type="password"
          :placeholder="site ? SENSITIVE_PLACEHOLDER_EDIT : SENSITIVE_PLACEHOLDER_CREATE"
          :error="fieldErrors.rss"
        />
      </div>

      <div class="admin-toggle-row">
        <div class="admin-toggle-copy">
          <span>启用站点</span>
          <small>停用后搜索不会访问这个站点</small>
        </div>
        <ToggleSwitch v-model="isActive" ariaLabel="启用站点" />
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
