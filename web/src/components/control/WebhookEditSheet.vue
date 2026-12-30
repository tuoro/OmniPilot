<script setup lang="ts">
import { ref, useId, watch } from 'vue'
import { errorMessage, webhooksApi } from '../../api/client'
import type { WebhookPatchRequest, WebhookView } from '../../api/types'
import { WEBHOOK_EVENTS } from '../../lib/control'
import AppButton from '../AppButton.vue'
import Icon from '../Icon.vue'
import Sheet from '../Sheet.vue'
import StepperInput from '../StepperInput.vue'
import ToggleSwitch from '../ToggleSwitch.vue'

const props = defineProps<{
  open: boolean
  webhook: WebhookView | null
}>()

const emit = defineEmits<{
  'update:open': [value: boolean]
  saved: [webhook: WebhookView]
}>()

const uid = useId()
const nameId = `${uid}-name`
const urlId = `${uid}-url`
const secretId = `${uid}-secret`
const nameInput = ref<HTMLInputElement | null>(null)
const urlInput = ref<HTMLInputElement | null>(null)

const name = ref('')
const url = ref('')
const secret = ref('')
const events = ref<string[]>([])
const timeout = ref(10)
const enabled = ref(true)
const error = ref('')
const saving = ref(false)

function reset(): void {
  const hook = props.webhook
  name.value = hook?.name ?? ''
  url.value = ''
  secret.value = ''
  events.value = hook ? [...hook.events] : []
  timeout.value = hook?.timeout_secs ?? 10
  enabled.value = hook?.enabled ?? true
  error.value = ''
  saving.value = false
}

watch(
  () => props.open,
  (open) => {
    if (open) reset()
  },
  { immediate: true },
)

function toggleEvent(value: string): void {
  if (events.value.includes(value)) {
    events.value = events.value.filter((entry) => entry !== value)
  } else {
    events.value = [...events.value, value]
  }
  if (error.value) error.value = ''
}

function sameEvents(current: readonly string[], original: readonly string[]): boolean {
  if (current.length !== original.length) return false
  const set = new Set(original)
  return current.every((value) => set.has(value))
}

async function save(): Promise<void> {
  if (saving.value) return
  const hook = props.webhook
  if (!hook) return
  error.value = ''

  const trimmedName = name.value.trim()
  if (!trimmedName) {
    error.value = '先给这个 Webhook 起个名字'
    nameInput.value?.focus()
    return
  }
  const trimmedUrl = url.value.trim()
  if (trimmedUrl && !/^https?:\/\//i.test(trimmedUrl)) {
    error.value = '回调地址要以 http:// 或 https:// 开头'
    urlInput.value?.focus()
    return
  }

  const payload: WebhookPatchRequest = {}
  if (trimmedName !== hook.name) payload.name = trimmedName
  if (trimmedUrl !== '') payload.url = trimmedUrl
  const trimmedSecret = secret.value.trim()
  if (trimmedSecret !== '') payload.secret = trimmedSecret
  const selectedEvents = WEBHOOK_EVENTS.filter((event) => events.value.includes(event.value)).map(
    (event) => event.value,
  )
  if (!sameEvents(selectedEvents, hook.events)) payload.events = selectedEvents
  if (timeoutChanged(hook)) payload.timeout_secs = timeout.value
  if (enabled.value !== hook.enabled) payload.enabled = enabled.value

  saving.value = true
  try {
    const updated = await webhooksApi.update(hook.id, payload)
    emit('saved', updated)
    emit('update:open', false)
  } catch (err) {
    error.value = errorMessage(err, '保存失败，请稍后重试')
  } finally {
    saving.value = false
  }
}

function timeoutChanged(hook: WebhookView): boolean {
  return timeout.value !== hook.timeout_secs
}

function cancel(): void {
  if (saving.value) return
  emit('update:open', false)
}

function onSheetOpen(value: boolean): void {
  emit('update:open', value)
}
</script>

<template>
  <Sheet
    :open="open"
    ariaLabel="编辑 Webhook"
    panel-class="webhook-sheet"
    @update:open="onSheetOpen"
  >
    <h3>编辑 Webhook</h3>
    <p class="d0">地址和密钥留空就不改动。列表里显示的是脱敏地址。</p>

    <div class="webhook-form-grid">
      <div class="field">
        <label class="field-label" :for="nameId">名称</label>
        <div class="fld">
          <input
            :id="nameId"
            ref="nameInput"
            v-model="name"
            type="text"
            maxlength="64"
            autocomplete="off"
            @input="error = ''"
          />
        </div>
      </div>
      <div class="field">
        <label class="field-label" :for="urlId">回调地址</label>
        <div class="fld">
          <input
            :id="urlId"
            ref="urlInput"
            v-model="url"
            type="url"
            placeholder="不修改就留空"
            autocomplete="off"
            @input="error = ''"
          />
        </div>
      </div>
      <div class="field">
        <label class="field-label" :for="secretId">密钥</label>
        <div class="fld">
          <input
            :id="secretId"
            v-model="secret"
            type="password"
            placeholder="不修改就留空"
            autocomplete="off"
            @input="error = ''"
          />
        </div>
      </div>
      <div class="field">
        <span class="field-label">超时秒数</span>
        <StepperInput v-model="timeout" :min="1" :max="30" :step="1" ariaLabel="超时秒数" />
      </div>
    </div>

    <div class="field webhook-events-field">
      <span class="field-label">订阅事件</span>
      <div class="scope-grid event-grid" role="group" aria-label="订阅事件">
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
    </div>

    <div class="sw0 webhook-enabled-row">
      <span>启用</span>
      <ToggleSwitch v-model="enabled" ariaLabel="启用这个 Webhook" />
    </div>

    <template #footer>
      <span class="pf-editor-error" role="alert">{{ error }}</span>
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
