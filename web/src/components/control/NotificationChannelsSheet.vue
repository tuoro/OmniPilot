<script setup lang="ts">
import { computed, reactive, ref, watch } from 'vue'
import { errorMessage, extractFieldErrors, notificationsApi } from '../../api/client'
import type {
  NotificationCreateRequest,
  NotificationKind,
  NotificationPatchRequest,
  NotificationView,
} from '../../api/types'
import { isRecord, isRedactedText, configString } from '../../lib/admin'
import { WEBHOOK_EVENTS, notificationKindLabel } from '../../lib/control'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Badge from '../Badge.vue'
import Icon from '../Icon.vue'
import SegmentedControl from '../SegmentedControl.vue'
import Sheet from '../Sheet.vue'
import TextField from '../TextField.vue'
import ToggleSwitch from '../ToggleSwitch.vue'
import type { IconName } from '../Icon.vue'
import AdminDeleteConfirm from './AdminDeleteConfirm.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'
type SheetView = 'list' | 'form'

interface TestState {
  phase: 'idle' | 'loading' | 'done'
  ok: boolean
  message: string
}

interface OriginalConfig {
  chatId: string
  telegramBase: string
  wecomBase: string
  barkBase: string
  hookHeaders: string
}

const props = defineProps<{ open: boolean }>()

const emit = defineEmits<{
  'update:open': [value: boolean]
}>()

const KIND_OPTIONS = [
  { value: 'telegram', label: 'Telegram' },
  { value: 'wecom', label: '企业微信' },
  { value: 'bark', label: 'Bark' },
  { value: 'webhook', label: 'Webhook' },
]

const FIELD_KEYS = new Set([
  'name',
  'kind',
  'events',
  'enabled',
  'config.bot_token',
  'config.chat_id',
  'config.base_url',
  'config.webhook_url',
  'config.key',
  'config.url',
  'config.device_key',
  'config.secret',
  'config.headers',
])

const channels = ref<NotificationView[]>([])
const loaded = ref(false)
const loading = ref(false)
const loadError = ref<string | null>(null)
const testStates = reactive<Record<number, TestState>>({})
const rowErrors = reactive<Record<number, string>>({})
const toggling = reactive(new Set<number>())
const deletingId = ref<number | null>(null)
const deleteErrors = reactive<Record<number, string>>({})

const view = ref<SheetView>('list')
const editing = ref<NotificationView | null>(null)
const name = ref('')
const kind = ref<NotificationKind>('telegram')
const events = ref<string[]>([])
const enabled = ref(true)
const botToken = ref('')
const chatId = ref('')
const telegramBase = ref('')
const wecomWebhookUrl = ref('')
const wecomKey = ref('')
const wecomBase = ref('')
const barkUrl = ref('')
const barkDeviceKey = ref('')
const barkBase = ref('')
const hookUrl = ref('')
const hookSecret = ref('')
const hookHeaders = ref('')
const original = ref<OriginalConfig>({
  chatId: '',
  telegramBase: '',
  wecomBase: '',
  barkBase: '',
  hookHeaders: '',
})
const fieldErrors = reactive<Record<string, string>>({})
const formError = ref('')
const saving = ref(false)

const state = computed<ListState>(() => {
  if (!loaded.value) return loadError.value ? 'error' : 'loading'
  return channels.value.length === 0 ? 'empty' : 'ready'
})

async function load(): Promise<void> {
  if (loading.value) return
  loading.value = true
  if (!loaded.value) loadError.value = null
  try {
    const page = await notificationsApi.list({ page: 1, page_size: 50 })
    channels.value = page.items
    loaded.value = true
    loadError.value = null
  } catch (error) {
    loadError.value = errorMessage(error, '通知渠道没有加载出来')
  } finally {
    loading.value = false
  }
}

watch(
  () => props.open,
  (open) => {
    if (!open) return
    channels.value = []
    loaded.value = false
    loadError.value = null
    view.value = 'list'
    editing.value = null
    for (const key of Object.keys(testStates)) delete testStates[Number(key)]
    for (const key of Object.keys(rowErrors)) delete rowErrors[Number(key)]
    for (const key of Object.keys(deleteErrors)) delete deleteErrors[Number(key)]
    toggling.clear()
    void load()
  },
  { immediate: true },
)

function clearErrors(): void {
  for (const key of Object.keys(fieldErrors)) delete fieldErrors[key]
  formError.value = ''
}

function clearConfigFields(): void {
  botToken.value = ''
  chatId.value = ''
  telegramBase.value = ''
  wecomWebhookUrl.value = ''
  wecomKey.value = ''
  wecomBase.value = ''
  barkUrl.value = ''
  barkDeviceKey.value = ''
  barkBase.value = ''
  hookUrl.value = ''
  hookSecret.value = ''
  hookHeaders.value = ''
}

function openCreate(): void {
  editing.value = null
  name.value = ''
  kind.value = 'telegram'
  events.value = []
  enabled.value = true
  clearConfigFields()
  original.value = { chatId: '', telegramBase: '', wecomBase: '', barkBase: '', hookHeaders: '' }
  clearErrors()
  saving.value = false
  view.value = 'form'
}

function openEdit(channel: NotificationView): void {
  editing.value = channel
  name.value = channel.name
  kind.value = channel.kind
  events.value = [...channel.events]
  enabled.value = channel.enabled
  clearConfigFields()
  const config = channel.config
  if (channel.kind === 'telegram') {
    chatId.value = configString(config, 'chat_id')
    telegramBase.value = configString(config, 'base_url')
  } else if (channel.kind === 'wecom') {
    wecomBase.value = configString(config, 'base_url')
  } else if (channel.kind === 'bark') {
    barkBase.value = configString(config, 'base_url')
  } else if (channel.kind === 'webhook' && isRecord(config) && isRecord(config.headers)) {
    const headers = config.headers
    const safe = Object.values(headers).every(
      (value) => typeof value === 'string' && !isRedactedText(value),
    )
    if (safe && Object.keys(headers).length > 0) {
      hookHeaders.value = JSON.stringify(headers)
    }
  }
  original.value = {
    chatId: chatId.value,
    telegramBase: telegramBase.value,
    wecomBase: wecomBase.value,
    barkBase: barkBase.value,
    hookHeaders: hookHeaders.value,
  }
  clearErrors()
  saving.value = false
  view.value = 'form'
}

function backToList(): void {
  if (saving.value) return
  view.value = 'list'
  editing.value = null
  clearErrors()
}

function parseKind(value: string): NotificationKind {
  if (value === 'wecom') return 'wecom'
  if (value === 'bark') return 'bark'
  if (value === 'webhook') return 'webhook'
  return 'telegram'
}

function toggleEvent(value: string): void {
  if (events.value.includes(value)) {
    events.value = events.value.filter((entry) => entry !== value)
  } else {
    events.value = [...events.value, value]
  }
}

function sameEvents(current: readonly string[], originalEvents: readonly string[]): boolean {
  if (current.length !== originalEvents.length) return false
  const set = new Set(originalEvents)
  return current.every((value) => set.has(value))
}

function eventsText(channel: NotificationView): string {
  if (channel.events.length === 0) return '全部事件'
  return channel.events
    .map((event) => WEBHOOK_EVENTS.find((entry) => entry.value === event)?.label ?? event)
    .join('、')
}

function configChanged(channel: NotificationView | null): boolean {
  if (!channel) return true
  if (parseKind(kind.value) !== channel.kind) return true
  const typedSecret =
    botToken.value.trim() !== '' ||
    wecomWebhookUrl.value.trim() !== '' ||
    wecomKey.value.trim() !== '' ||
    barkUrl.value.trim() !== '' ||
    barkDeviceKey.value.trim() !== '' ||
    hookUrl.value.trim() !== '' ||
    hookSecret.value.trim() !== ''
  if (typedSecret) return true
  return (
    chatId.value !== original.value.chatId ||
    telegramBase.value !== original.value.telegramBase ||
    wecomBase.value !== original.value.wecomBase ||
    barkBase.value !== original.value.barkBase ||
    hookHeaders.value !== original.value.hookHeaders
  )
}

function looksLikeUrl(value: string): boolean {
  return /^https?:\/\//i.test(value)
}

function requireUrl(value: string, field: string, label: string): string | null {
  const trimmed = value.trim()
  if (!trimmed) {
    fieldErrors[field] = `填写${label}`
    return null
  }
  if (!looksLikeUrl(trimmed)) {
    fieldErrors[field] = `${label}要以 http:// 或 https:// 开头`
    return null
  }
  return trimmed
}

function buildConfig(hasExistingSecret: boolean): Record<string, unknown> | null {
  const currentKind = parseKind(kind.value)
  if (currentKind === 'telegram') {
    const token = botToken.value.trim()
    const chat = chatId.value.trim()
    let valid = true
    if (!token) {
      fieldErrors['config.bot_token'] = hasExistingSecret
        ? '修改配置时需要重新填写 Bot Token'
        : '填写 Bot Token'
      valid = false
    }
    if (!chat) {
      fieldErrors['config.chat_id'] = '填写 Chat ID'
      valid = false
    }
    const base = telegramBase.value.trim()
    if (base && !looksLikeUrl(base)) {
      fieldErrors['config.base_url'] = 'Base URL 要以 http:// 或 https:// 开头'
      valid = false
    }
    if (!valid) return null
    const config: Record<string, unknown> = { bot_token: token, chat_id: chat }
    if (base) config.base_url = base
    return config
  }
  if (currentKind === 'wecom') {
    const url = wecomWebhookUrl.value.trim()
    const key = wecomKey.value.trim()
    let valid = true
    if (!url && !key) {
      fieldErrors['config.webhook_url'] = hasExistingSecret
        ? '修改配置时需要重新填写 Webhook 地址或 Key'
        : '填写 Webhook 地址或 Key'
      valid = false
    }
    if (url && !looksLikeUrl(url)) {
      fieldErrors['config.webhook_url'] = 'Webhook 地址要以 http:// 或 https:// 开头'
      valid = false
    }
    const base = wecomBase.value.trim()
    if (base && !looksLikeUrl(base)) {
      fieldErrors['config.base_url'] = 'Base URL 要以 http:// 或 https:// 开头'
      valid = false
    }
    if (!valid) return null
    const config: Record<string, unknown> = {}
    if (url) config.webhook_url = url
    if (key) config.key = key
    if (base) config.base_url = base
    return config
  }
  if (currentKind === 'bark') {
    const url = barkUrl.value.trim()
    const deviceKey = barkDeviceKey.value.trim()
    let valid = true
    if (!url && !deviceKey) {
      fieldErrors['config.url'] = hasExistingSecret
        ? '修改配置时需要重新填写 Bark 地址或 Device Key'
        : '填写 Bark 地址或 Device Key'
      valid = false
    }
    if (url && !looksLikeUrl(url)) {
      fieldErrors['config.url'] = 'Bark 地址要以 http:// 或 https:// 开头'
      valid = false
    }
    const base = barkBase.value.trim()
    if (base && !looksLikeUrl(base)) {
      fieldErrors['config.base_url'] = 'Base URL 要以 http:// 或 https:// 开头'
      valid = false
    }
    if (!valid) return null
    const config: Record<string, unknown> = {}
    if (url) config.url = url
    if (deviceKey) config.device_key = deviceKey
    if (base) config.base_url = base
    return config
  }
  const url = requireUrl(
    hookUrl.value,
    'config.url',
    hasExistingSecret ? '回调地址（修改配置时需重新填写）' : '回调地址',
  )
  const secret = hookSecret.value.trim()
  const headersRaw = hookHeaders.value.trim()
  let headers: Record<string, string> | null = null
  let headersValid = true
  if (headersRaw) {
    try {
      const parsed: unknown = JSON.parse(headersRaw)
      if (!isRecord(parsed) || Object.values(parsed).some((value) => typeof value !== 'string')) {
        fieldErrors['config.headers'] = '请求头须为 JSON 对象，值都是字符串'
        headersValid = false
      } else {
        headers = {}
        for (const [key, value] of Object.entries(parsed)) {
          if (typeof value === 'string') headers[key] = value
        }
      }
    } catch {
      fieldErrors['config.headers'] = '请求头不是合法的 JSON'
      headersValid = false
    }
  }
  if (!url || !headersValid) return null
  const config: Record<string, unknown> = { url }
  if (secret) config.secret = secret
  if (headers && Object.keys(headers).length > 0) config.headers = headers
  return config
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
  // 后端校验整个 config 对象时 location 只有 "config"，没有单字段位置，放到表单底部。
  if (errors.config) {
    formError.value = errors.config
  } else if (!mapped) {
    formError.value = errorMessage(error, '通知渠道没有保存成功')
  }
}

function replaceChannel(updated: NotificationView): void {
  const index = channels.value.findIndex((entry) => entry.id === updated.id)
  if (index >= 0) channels.value.splice(index, 1, updated)
  else channels.value.push(updated)
}

async function saveChannel(): Promise<void> {
  if (saving.value) return
  clearErrors()
  const nameValue = name.value.trim()
  if (!nameValue) {
    fieldErrors.name = '填写渠道名称'
    return
  }
  const selectedEvents = WEBHOOK_EVENTS.filter((event) => events.value.includes(event.value)).map(
    (event) => event.value,
  )
  const channel = editing.value
  if (channel) {
    const payload: NotificationPatchRequest = {}
    const kindValue = parseKind(kind.value)
    if (nameValue !== channel.name) payload.name = nameValue
    if (kindValue !== channel.kind) payload.kind = kindValue
    if (!sameEvents(selectedEvents, channel.events)) payload.events = selectedEvents
    if (enabled.value !== channel.enabled) payload.enabled = enabled.value
    if (configChanged(channel)) {
      const config = buildConfig(channel.kind === kindValue && channel.has_secret)
      if (!config) return
      payload.config = config
    }
    if (Object.keys(payload).length === 0) {
      backToList()
      return
    }
    saving.value = true
    try {
      const updated = await notificationsApi.update(channel.id, payload)
      replaceChannel(updated)
      view.value = 'list'
      editing.value = null
    } catch (error) {
      applyServerError(error)
    } finally {
      saving.value = false
    }
    return
  }
  const config = buildConfig(false)
  if (!config) return
  const payload: NotificationCreateRequest = {
    name: nameValue,
    kind: parseKind(kind.value),
    config,
    events: selectedEvents,
    enabled: enabled.value,
  }
  saving.value = true
  try {
    const created = await notificationsApi.create(payload)
    replaceChannel(created)
    view.value = 'list'
  } catch (error) {
    applyServerError(error)
  } finally {
    saving.value = false
  }
}

function testLabel(id: number): string {
  const stateForRow = testStates[id]
  if (!stateForRow || stateForRow.phase === 'idle') return '发送测试'
  if (stateForRow.phase === 'loading') return '发送中…'
  return stateForRow.ok ? '已送达' : '发送失败'
}

function testIcon(id: number): IconName | undefined {
  const stateForRow = testStates[id]
  if (!stateForRow || stateForRow.phase !== 'done') return undefined
  return stateForRow.ok ? 'check' : 'x'
}

function testMessage(id: number): string {
  const stateForRow = testStates[id]
  return stateForRow && stateForRow.phase === 'done' ? stateForRow.message : ''
}

async function sendTest(channel: NotificationView): Promise<void> {
  if (testStates[channel.id]?.phase === 'loading') return
  delete rowErrors[channel.id]
  testStates[channel.id] = { phase: 'loading', ok: false, message: '' }
  try {
    const result = await notificationsApi.test(channel.id)
    testStates[channel.id] = { phase: 'done', ok: result.ok, message: result.message }
  } catch (error) {
    testStates[channel.id] = {
      phase: 'done',
      ok: false,
      message: errorMessage(error, '发送测试失败'),
    }
  }
}

async function toggleChannel(channel: NotificationView, next: boolean): Promise<void> {
  if (toggling.has(channel.id)) return
  const previous = channel.enabled
  channel.enabled = next
  toggling.add(channel.id)
  delete rowErrors[channel.id]
  try {
    const updated = await notificationsApi.update(channel.id, { enabled: next })
    replaceChannel(updated)
  } catch (error) {
    channel.enabled = previous
    rowErrors[channel.id] = errorMessage(error, '开关没有保存')
  } finally {
    toggling.delete(channel.id)
  }
}

async function removeChannel(channel: NotificationView): Promise<void> {
  if (deletingId.value !== null) return
  deletingId.value = channel.id
  delete deleteErrors[channel.id]
  try {
    await notificationsApi.remove(channel.id)
    channels.value = channels.value.filter((entry) => entry.id !== channel.id)
  } catch (error) {
    deleteErrors[channel.id] = errorMessage(error, '通知渠道没有删除成功')
  } finally {
    deletingId.value = null
  }
}

function onSheetOpen(value: boolean): void {
  emit('update:open', value)
}
</script>

<template>
  <Sheet
    :open="open"
    :ariaLabel="view === 'form' ? (editing ? '编辑通知渠道' : '添加通知渠道') : '通知渠道'"
    panel-class="notification-sheet admin-sheet"
    @update:open="onSheetOpen"
  >
    <template v-if="view === 'list'">
      <div class="admin-sheet-head">
        <div>
          <h3>通知渠道</h3>
          <p class="d0">入库、失败和追更结果会发到打开的渠道。</p>
        </div>
        <AppButton label="添加渠道" icon="plus" variant="pri" size="sm" @click="openCreate" />
      </div>

      <AsyncState
        :state="state"
        loading-title="正在加载通知渠道"
        error-title="通知渠道没有加载出来"
        :error-message="loadError ?? undefined"
        :retrying="loading"
        empty-title="还没有通知渠道"
        empty-message="添加渠道后，重要事件会推送到 Telegram、企业微信、Bark 或 Webhook。"
        skeleton="rows"
        :rows="3"
        @retry="load"
      >
        <div class="admin-list">
          <article v-for="channel in channels" :key="channel.id" class="admin-row">
            <div class="admin-row-main">
              <div class="admin-row-title">
                <span class="admin-row-name">{{ channel.name }}</span>
                <Badge :label="notificationKindLabel(channel.kind)" />
              </div>
              <div class="admin-row-meta">
                <span>{{ eventsText(channel) }}</span>
              </div>
            </div>
            <div class="admin-row-actions">
              <AppButton
                :label="testLabel(channel.id)"
                :icon="testIcon(channel.id)"
                variant="sec"
                size="xs"
                :state="testStates[channel.id]?.phase === 'loading' ? 'loading' : 'idle'"
                loading-text="发送中…"
                @click="sendTest(channel)"
              />
              <ToggleSwitch
                :model-value="channel.enabled"
                :ariaLabel="`${channel.name}开关`"
                :disabled="toggling.has(channel.id)"
                @update:model-value="(next: boolean) => toggleChannel(channel, next)"
              />
              <AppButton label="编辑" variant="sec" size="xs" @click="openEdit(channel)" />
              <AdminDeleteConfirm
                :busy="deletingId === channel.id"
                :error="deleteErrors[channel.id] ?? ''"
                :note="`删除渠道「${channel.name}」后无法恢复，后续事件不再通知。`"
                @confirm="removeChannel(channel)"
              />
            </div>
            <div
              v-if="testMessage(channel.id) || rowErrors[channel.id]"
              class="admin-row-detail"
            >
              <p
                v-if="testMessage(channel.id)"
                class="admin-test-result"
                :class="testStates[channel.id]?.ok ? 'good' : 'warn'"
              >
                {{ testMessage(channel.id) }}
              </p>
              <p v-if="rowErrors[channel.id]" class="control-inline-error" role="alert">
                {{ rowErrors[channel.id] }}
              </p>
            </div>
          </article>
        </div>
      </AsyncState>
    </template>

    <template v-else>
      <h3>{{ editing ? '编辑通知渠道' : '添加通知渠道' }}</h3>
      <p class="d0">
        {{
          editing
            ? '地址和密钥是脱敏内容：只改名称、事件或开关时可以留空；修改配置时需要重新填写。'
            : '选择渠道类型并填写配置；不选订阅事件表示全部事件。'
        }}
      </p>

      <div class="admin-form">
        <div class="admin-form-grid">
          <TextField
            v-model="name"
            class="field-span"
            label="名称"
            placeholder="例如 我的 Telegram"
            :error="fieldErrors.name"
          />
          <div class="admin-seg-field field-span">
            <span class="field-label">类型</span>
            <SegmentedControl
              :model-value="kind"
              :options="KIND_OPTIONS"
              ariaLabel="通知渠道类型"
              @update:model-value="(value: string) => (kind = parseKind(value))"
            />
          </div>
        </div>

        <template v-if="kind === 'telegram'">
          <TextField
            v-model="botToken"
            label="Bot Token"
            type="password"
            :placeholder="editing ? '不修改就留空' : '从 @BotFather 获取'"
            :error="fieldErrors['config.bot_token']"
          />
          <TextField
            v-model="chatId"
            label="Chat ID"
            placeholder="例如 123456789"
            :error="fieldErrors['config.chat_id']"
          />
          <TextField
            v-model="telegramBase"
            label="Base URL"
            type="url"
            placeholder="可选，留空使用官方地址"
            :error="fieldErrors['config.base_url']"
          />
        </template>

        <template v-else-if="kind === 'wecom'">
          <TextField
            v-model="wecomWebhookUrl"
            label="Webhook 地址"
            type="password"
            :placeholder="editing ? '不修改就留空' : '群机器人 Webhook 地址'"
            :error="fieldErrors['config.webhook_url']"
          />
          <TextField
            v-model="wecomKey"
            label="Key"
            type="password"
            :placeholder="editing ? '不修改就留空' : '群机器人 Key（与 Webhook 地址二选一）'"
            :error="fieldErrors['config.key']"
          />
          <TextField
            v-model="wecomBase"
            label="Base URL"
            type="url"
            placeholder="可选，留空使用官方地址"
            :error="fieldErrors['config.base_url']"
          />
        </template>

        <template v-else-if="kind === 'bark'">
          <TextField
            v-model="barkUrl"
            label="推送地址"
            type="password"
            :placeholder="editing ? '不修改就留空' : '例如 https://api.day.app/your_key'"
            :error="fieldErrors['config.url']"
          />
          <TextField
            v-model="barkDeviceKey"
            label="Device Key"
            type="password"
            :placeholder="editing ? '不修改就留空' : '与推送地址二选一'"
            :error="fieldErrors['config.device_key']"
          />
          <TextField
            v-model="barkBase"
            label="Base URL"
            type="url"
            placeholder="可选，留空使用官方地址"
            :error="fieldErrors['config.base_url']"
          />
        </template>

        <template v-else>
          <TextField
            v-model="hookUrl"
            label="回调地址"
            type="password"
            :placeholder="editing ? '不修改就留空' : 'https://example.com/notify'"
            :error="fieldErrors['config.url']"
          />
          <TextField
            v-model="hookSecret"
            label="签名密钥"
            type="password"
            :placeholder="editing ? '不修改就留空' : '可选，留空不签名'"
            :error="fieldErrors['config.secret']"
          />
          <TextField
            v-model="hookHeaders"
            label="请求头（JSON）"
            placeholder='可选，例如 {"Authorization": "Bearer ..."}'
            :error="fieldErrors['config.headers']"
          />
          <p class="admin-hint">
            含凭据的请求头只显示脱敏内容；修改配置时留空表示不设置请求头。
          </p>
        </template>

        <div class="admin-form-section">
          <span class="admin-form-section-title">订阅事件</span>
          <div class="scope-grid" role="group" aria-label="订阅事件">
            <button
              v-for="event in WEBHOOK_EVENTS"
              :key="event.value"
              type="button"
              class="scope-option"
              :class="{ on: events.includes(event.value) }"
              :aria-pressed="events.includes(event.value)"
              @click="toggleEvent(event.value)"
            >
              <span class="scope-check" aria-hidden="true"><Icon name="check" /></span>
              <span class="scope-text">
                <span>{{ event.label }}</span>
                <small class="mono">{{ event.value }}</small>
              </span>
            </button>
          </div>
          <p class="admin-hint">不选表示全部事件。</p>
        </div>

        <div class="admin-toggle-row">
          <div class="admin-toggle-copy">
            <span>启用渠道</span>
            <small>停用后不会收到通知</small>
          </div>
          <ToggleSwitch v-model="enabled" ariaLabel="启用渠道" />
        </div>
      </div>
    </template>

    <template #footer>
      <template v-if="view === 'form'">
        <span class="pf-editor-error" role="alert">{{ formError }}</span>
        <AppButton label="取消" variant="sec" :disabled="saving" @click="backToList" />
        <AppButton
          label="保存"
          variant="pri"
          :state="saving ? 'loading' : 'idle'"
          loading-text="保存中…"
          @click="saveChannel"
        />
      </template>
      <template v-else>
        <AppButton label="关闭" variant="sec" @click="emit('update:open', false)" />
      </template>
    </template>
  </Sheet>
</template>
