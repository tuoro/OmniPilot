<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref } from 'vue'
import { errorMessage, webhooksApi } from '../../api/client'
import type { WebhookDeliveryResult, WebhookView } from '../../api/types'
import {
  WEBHOOK_EVENTS,
  WEBHOOK_SIGNATURE_NOTE,
  buildWebhookContract,
  copyText,
  webhookDeliveryText,
  webhookEventLabel,
} from '../../lib/control'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Fold from '../Fold.vue'
import Icon from '../Icon.vue'
import ToggleSwitch from '../ToggleSwitch.vue'
import type { IconName } from '../Icon.vue'
import AdminDeleteConfirm from './AdminDeleteConfirm.vue'
import WebhookEditSheet from './WebhookEditSheet.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'

interface TestState {
  phase: 'loading' | 'done' | 'failed'
  result: WebhookDeliveryResult | null
  error: string
}

const webhooks = ref<WebhookView[]>([])
const loaded = ref(false)
const loading = ref(false)
const loadError = ref<string | null>(null)
const toggling = reactive(new Set<number>())
const testStates = reactive<Record<number, TestState>>({})
const cardErrors = reactive<Record<number, string>>({})
const sigOpenId = ref<number | null>(null)

const editOpen = ref(false)
const editing = ref<WebhookView | null>(null)
const deletingId = ref<number | null>(null)
const deleteErrors = reactive<Record<number, string>>({})

const contractState = ref<'idle' | 'copied' | 'failed'>('idle')
let contractTimer: number | undefined

const state = computed<ListState>(() => {
  if (!loaded.value) return loadError.value ? 'error' : 'loading'
  return webhooks.value.length === 0 ? 'empty' : 'ready'
})

async function loadWebhooks(): Promise<void> {
  if (loading.value) return
  loading.value = true
  if (!loaded.value) loadError.value = null
  try {
    const page = await webhooksApi.list({ page: 1, page_size: 50 })
    webhooks.value = page.items
    loaded.value = true
    loadError.value = null
  } catch (error) {
    loadError.value = errorMessage(error, 'Webhook 列表没有加载出来')
  } finally {
    loading.value = false
  }
}

function replaceWebhook(updated: WebhookView): void {
  webhooks.value = webhooks.value.map((entry) => (entry.id === updated.id ? updated : entry))
}

async function toggleWebhook(hook: WebhookView, next: boolean): Promise<void> {
  if (toggling.has(hook.id)) return
  const previous = hook.enabled
  hook.enabled = next
  toggling.add(hook.id)
  delete cardErrors[hook.id]
  try {
    const updated = await webhooksApi.update(hook.id, { enabled: next })
    replaceWebhook(updated)
  } catch (error) {
    hook.enabled = previous
    cardErrors[hook.id] = errorMessage(error, '开关没有保存')
  } finally {
    toggling.delete(hook.id)
  }
}

/* ---------- 发送测试 ---------- */

function testPhase(id: number): 'idle' | 'loading' | 'done' | 'failed' {
  return testStates[id]?.phase ?? 'idle'
}

function testLabel(id: number): string {
  const current = testStates[id]
  if (!current) return '发送测试'
  if (current.phase === 'loading') return '发送中…'
  if (current.phase === 'failed') return '发送失败'
  return current.result?.ok ? '已送达' : '发送失败'
}

function testIcon(id: number): IconName | undefined {
  const current = testStates[id]
  if (!current || current.phase === 'loading') return undefined
  if (current.phase === 'failed') return 'x'
  return current.result?.ok ? 'check' : 'x'
}

function testSettled(id: number): boolean {
  const phase = testStates[id]?.phase
  return phase === 'done' || phase === 'failed'
}

function resultText(id: number): string {
  const current = testStates[id]
  return current?.phase === 'done' && current.result ? webhookDeliveryText(current.result) : ''
}

function resultOk(id: number): boolean {
  return testStates[id]?.result?.ok === true
}

function resultMessage(id: number): string {
  return testStates[id]?.result?.message ?? ''
}

function testError(id: number): string {
  const current = testStates[id]
  return current?.phase === 'failed' ? current.error : ''
}

async function testWebhook(hook: WebhookView): Promise<void> {
  if (testStates[hook.id]?.phase === 'loading') return
  delete cardErrors[hook.id]
  testStates[hook.id] = { phase: 'loading', result: null, error: '' }
  try {
    const result = await webhooksApi.test(hook.id)
    testStates[hook.id] = { phase: 'done', result, error: '' }
  } catch (error) {
    testStates[hook.id] = { phase: 'failed', result: null, error: errorMessage(error, '发送测试失败') }
  }
}

function toggleSig(id: number): void {
  sigOpenId.value = sigOpenId.value === id ? null : id
}

/* ---------- 编辑 ---------- */

function openCreate(): void {
  editing.value = null
  editOpen.value = true
}

function openEdit(hook: WebhookView): void {
  editing.value = hook
  editOpen.value = true
}

function onSaved(updated: WebhookView): void {
  const index = webhooks.value.findIndex((entry) => entry.id === updated.id)
  if (index >= 0) webhooks.value.splice(index, 1, updated)
  else webhooks.value.push(updated)
  delete cardErrors[updated.id]
}

async function removeWebhook(hook: WebhookView): Promise<void> {
  if (deletingId.value !== null) return
  deletingId.value = hook.id
  delete deleteErrors[hook.id]
  try {
    await webhooksApi.remove(hook.id)
    webhooks.value = webhooks.value.filter((entry) => entry.id !== hook.id)
  } catch (error) {
    deleteErrors[hook.id] = errorMessage(error, 'Webhook 没有删除成功')
  } finally {
    deletingId.value = null
  }
}

/* ---------- 复制契约 ---------- */

async function copyContract(): Promise<void> {
  const ok = await copyText(buildWebhookContract())
  contractState.value = ok ? 'copied' : 'failed'
  if (contractTimer !== undefined) window.clearTimeout(contractTimer)
  contractTimer = window.setTimeout(() => {
    contractTimer = undefined
    contractState.value = 'idle'
  }, 2600)
}

onMounted(() => {
  void loadWebhooks()
})

onBeforeUnmount(() => {
  if (contractTimer !== undefined) window.clearTimeout(contractTimer)
})
</script>

<template>
  <section class="sct control-webhooks" aria-label="Webhook 与 AI 写插件">
    <div class="webhook-grid">
      <div class="webhook-main">
        <div class="section-head">
          <div class="sh">
            <h2>Webhook</h2>
            <span class="s">事件发生时向你的地址发送 POST</span>
          </div>
          <div class="admin-head-actions">
            <AppButton label="添加 Webhook" icon="plus" variant="sec" size="sm" @click="openCreate" />
          </div>
        </div>

        <AsyncState
          :state="state"
          loading-title="正在加载 Webhook"
          error-title="Webhook 列表没有加载出来"
          :error-message="loadError ?? undefined"
          :retrying="loading"
          empty-title="还没有 Webhook"
          empty-message="添加 Webhook 后，这里会列出订阅的事件和开关。"
          skeleton="rows"
          :rows="2"
          @retry="loadWebhooks"
        >
          <div class="webhook-list">
            <article v-for="hook in webhooks" :key="hook.id" class="webhook-card">
              <div class="webhook-head">
                <div class="webhook-name-line">
                  <h3 class="webhook-name el">{{ hook.name }}</h3>
                  <button type="button" class="text-link webhook-edit" @click="openEdit(hook)">
                    编辑
                  </button>
                </div>
                <ToggleSwitch
                  :model-value="hook.enabled"
                  :ariaLabel="`${hook.name}开关`"
                  :disabled="toggling.has(hook.id)"
                  @update:model-value="(next: boolean) => toggleWebhook(hook, next)"
                />
              </div>

              <p class="webhook-url mono" :title="hook.url">{{ hook.url }}</p>

              <div class="webhook-events">
                <span v-for="event in hook.events" :key="event" class="webhook-event">
                  {{ webhookEventLabel(event) }}
                </span>
                <span v-if="hook.events.length === 0" class="t3">没有订阅事件</span>
              </div>

              <div class="webhook-actions">
                <AppButton
                  :label="testLabel(hook.id)"
                  :icon="testIcon(hook.id)"
                  variant="sec"
                  size="xs"
                  :state="testPhase(hook.id) === 'loading' ? 'loading' : 'idle'"
                  loading-text="发送中…"
                  @click="testWebhook(hook)"
                />
                <span class="webhook-secret-state t3">
                  {{ hook.has_secret ? '已设置签名密钥' : '未设置签名密钥' }}
                </span>
                <AdminDeleteConfirm
                  :busy="deletingId === hook.id"
                  :error="deleteErrors[hook.id] ?? ''"
                  :note="`删除 Webhook「${hook.name}」后无法恢复，已发送的事件不会重放。`"
                  @confirm="removeWebhook(hook)"
                />
              </div>

              <p v-if="cardErrors[hook.id]" class="control-inline-error" role="alert">
                {{ cardErrors[hook.id] }}
              </p>

              <div v-if="testSettled(hook.id)" class="webhook-result-block">
                <p
                  v-if="resultText(hook.id)"
                  class="webhook-result"
                  :class="resultOk(hook.id) ? 'good' : 'warn'"
                >
                  {{ resultText(hook.id) }}
                </p>
                <p v-else-if="testError(hook.id)" class="webhook-result warn" role="alert">
                  {{ testError(hook.id) }}
                </p>
                <p v-if="resultMessage(hook.id)" class="webhook-result-msg t3">
                  {{ resultMessage(hook.id) }}
                </p>
                <button
                  type="button"
                  class="text-link webhook-sig-toggle"
                  :aria-expanded="sigOpenId === hook.id ? 'true' : 'false'"
                  @click="toggleSig(hook.id)"
                >
                  签名说明
                </button>
                <Fold :open="sigOpenId === hook.id">
                  <p class="webhook-sig-text t3">{{ WEBHOOK_SIGNATURE_NOTE }}</p>
                </Fold>
              </div>
            </article>
          </div>
        </AsyncState>
      </div>

      <aside class="webhook-contract">
        <span class="webhook-contract-icon" aria-hidden="true"><Icon name="ai" /></span>
        <h2>让 AI 帮你写插件</h2>
        <p>
          插件是独立运行的小服务：接收 Webhook，需要时再调用 OmniPilot 的接口。复制这份契约交给
          Codex 或 Claude，里面写明了 {{ WEBHOOK_EVENTS.length }}
          种事件的字段、HMAC-SHA256 签名校验方法和重试规则。
        </p>
        <AppButton
          label="复制插件开发契约"
          icon="copy"
          variant="sec"
          @click="copyContract"
        />
        <p v-if="contractState === 'copied'" class="webhook-copy-feedback good" role="status">
          已复制，粘贴给 AI 即可
        </p>
        <p v-else-if="contractState === 'failed'" class="webhook-copy-feedback warn" role="alert">
          复制失败，请手动复制。
        </p>
      </aside>
    </div>

    <WebhookEditSheet v-model:open="editOpen" :webhook="editing" @saved="onSaved" />
  </section>
</template>
