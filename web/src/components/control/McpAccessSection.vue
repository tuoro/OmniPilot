<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { errorMessage, mcpApi } from '../../api/client'
import type { CreatedMcpKeyResponse, McpApiKeyRecord, McpAuditRecord } from '../../api/types'
import {
  MCP_IDES,
  auditStatusLabel,
  buildMcpConfig,
  copyText,
  highlightConfig,
  keyExpiryText,
  keyLastUsedText,
  keyScopeSummary,
  mcpToolAction,
} from '../../lib/control'
import { formatDateTimeSeconds } from '../../lib/format'
import { useAuth } from '../../stores/auth'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import SegmentedControl from '../SegmentedControl.vue'
import type { IconName } from '../Icon.vue'
import McpKeySheet from './McpKeySheet.vue'

type ListState = 'loading' | 'error' | 'empty' | 'ready'

const { isSuperuser } = useAuth()

/* ---------- 接入配置 ---------- */

const ide = ref('claude')
const rawKey = ref<string | null>(null)
const issuedKeyId = ref<number | null>(null)

const configText = computed(() =>
  buildMcpConfig(ide.value, rawKey.value, window.location.origin),
)
const configLines = computed(() => highlightConfig(configText.value))

type CopyState = 'idle' | 'copied' | 'failed'
const copyState = ref<CopyState>('idle')
let copyTimer: number | undefined

const copyLabel = computed(() => {
  if (copyState.value === 'copied') return '已复制'
  if (copyState.value === 'failed') return '复制失败'
  return '复制配置'
})
const copyIcon = computed<IconName>(() => {
  if (copyState.value === 'copied') return 'check'
  if (copyState.value === 'failed') return 'x'
  return 'copy'
})

async function copyConfig(): Promise<void> {
  const ok = await copyText(configText.value)
  copyState.value = ok ? 'copied' : 'failed'
  if (copyTimer !== undefined) window.clearTimeout(copyTimer)
  copyTimer = window.setTimeout(() => {
    copyTimer = undefined
    copyState.value = 'idle'
  }, 1800)
}

/* ---------- 密钥列表 ---------- */

const keys = ref<McpApiKeyRecord[]>([])
const keysLoaded = ref(false)
const keysLoading = ref(false)
const keysError = ref<string | null>(null)
let keysQueued = false

const keysState = computed<ListState>(() => {
  if (!keysLoaded.value) return keysError.value ? 'error' : 'loading'
  return keys.value.length === 0 ? 'empty' : 'ready'
})

async function loadKeys(): Promise<void> {
  if (keysLoading.value) {
    keysQueued = true
    return
  }
  keysLoading.value = true
  if (!keysLoaded.value) keysError.value = null
  try {
    keys.value = await mcpApi.listKeys()
    keysLoaded.value = true
    keysError.value = null
  } catch (error) {
    keysError.value = errorMessage(error, '密钥列表没有加载出来')
  } finally {
    keysLoading.value = false
    if (keysQueued) {
      keysQueued = false
      void loadKeys()
    }
  }
}

const keyNames = computed(() => new Map(keys.value.map((key) => [key.id, key.name])))

function auditKeyName(keyId: number | null): string {
  if (keyId === null) return '已吊销的密钥'
  return keyNames.value.get(keyId) ?? '已吊销的密钥'
}

/* ---------- 吊销（行内二次确认） ---------- */

const confirmingId = ref<number | null>(null)
const revokingId = ref<number | null>(null)
const revokeError = ref<{ id: number; message: string } | null>(null)
let confirmTimer: number | undefined

function clearConfirmTimer(): void {
  if (confirmTimer !== undefined) {
    window.clearTimeout(confirmTimer)
    confirmTimer = undefined
  }
}

function revokeLabel(id: number): string {
  if (revokingId.value === id) return '吊销中…'
  if (confirmingId.value === id) return '确认吊销'
  return '吊销'
}

function onRevokeClick(key: McpApiKeyRecord): void {
  if (revokingId.value !== null) return
  if (confirmingId.value === key.id) {
    void revokeKey(key)
    return
  }
  confirmingId.value = key.id
  revokeError.value = null
  clearConfirmTimer()
  confirmTimer = window.setTimeout(() => {
    confirmTimer = undefined
    confirmingId.value = null
  }, 3000)
}

async function revokeKey(key: McpApiKeyRecord): Promise<void> {
  clearConfirmTimer()
  revokingId.value = key.id
  revokeError.value = null
  try {
    await mcpApi.revokeKey(key.id)
    keys.value = keys.value.filter((entry) => entry.id !== key.id)
    if (confirmingId.value === key.id) confirmingId.value = null
    if (issuedKeyId.value === key.id) {
      rawKey.value = null
      issuedKeyId.value = null
    }
  } catch (error) {
    revokeError.value = { id: key.id, message: errorMessage(error, '吊销失败，请稍后重试') }
  } finally {
    revokingId.value = null
  }
}

/* ---------- 调用记录 ---------- */

const auditRecords = ref<McpAuditRecord[]>([])
const auditLoaded = ref(false)
const auditLoading = ref(false)
const auditError = ref<string | null>(null)

const auditState = computed<ListState>(() => {
  if (!auditLoaded.value) return auditError.value ? 'error' : 'loading'
  return auditRecords.value.length === 0 ? 'empty' : 'ready'
})

async function loadAudit(): Promise<void> {
  if (auditLoading.value) return
  auditLoading.value = true
  if (!auditLoaded.value) auditError.value = null
  try {
    const page = await mcpApi.audit({ page: 1, page_size: 50 })
    auditRecords.value = page.items
    auditLoaded.value = true
    auditError.value = null
  } catch (error) {
    auditError.value = errorMessage(error, '调用记录没有加载出来')
  } finally {
    auditLoading.value = false
  }
}

/* ---------- 签发 ---------- */

const keySheetOpen = ref(false)

function onKeyIssued(created: CreatedMcpKeyResponse): void {
  rawKey.value = created.raw_key
  issuedKeyId.value = created.id
  void loadKeys()
}

onMounted(() => {
  void loadKeys()
  void loadAudit()
})

onBeforeUnmount(() => {
  if (copyTimer !== undefined) window.clearTimeout(copyTimer)
  clearConfirmTimer()
})
</script>

<template>
  <section class="sct control-mcp" aria-labelledby="control-mcp-title">
    <div class="sh">
      <h2 id="control-mcp-title">接入 AI 助手</h2>
      <span class="s">助手通过 MCP 搜片、追更、推送下载，权限由密钥决定</span>
    </div>

    <div class="mcp-grid">
      <div class="mcp-config">
        <div class="mcp-toolbar">
          <SegmentedControl v-model="ide" :options="MCP_IDES" ariaLabel="选择 AI 助手" />
          <AppButton :label="copyLabel" :icon="copyIcon" variant="pri" size="sm" @click="copyConfig" />
        </div>
        <pre class="mcp-code" tabindex="0" aria-label="MCP 接入配置"><code><span
          v-for="(line, lineIndex) in configLines"
          :key="lineIndex"
          class="mcp-code-line"
        ><span
          v-for="(token, tokenIndex) in line"
          :key="tokenIndex"
          :class="token.kind === 'plain' ? undefined : `mcp-token-${token.kind}`"
        >{{ token.text }}</span></span></code></pre>
        <p class="mcp-code-hint t3">
          没有明文密钥时显示占位符，签发后会自动填入。明文只留在当前页面内存里，刷新就没了。
        </p>
      </div>

      <div class="mcp-keys">
        <div class="mcp-subhead">
          <b class="mcp-subtitle">密钥</b>
          <AppButton label="签发密钥" icon="plus" variant="sec" size="sm" @click="keySheetOpen = true" />
        </div>

        <AsyncState
          :state="keysState"
          loading-title="正在加载密钥"
          error-title="密钥列表没有加载出来"
          :error-message="keysError ?? undefined"
          :retrying="keysLoading"
          skeleton="rows"
          :rows="2"
          @retry="loadKeys"
        >
          <template #empty>
            <div class="mcp-empty">
              <p class="t2">还没有密钥。</p>
              <p class="t3">签发一个密钥，助手就能按你授予的权限访问 OmniPilot。</p>
            </div>
          </template>

          <p v-if="keysError" class="control-inline-error mcp-keys-refresh" role="alert">
            密钥列表刷新失败：{{ keysError }}
            <button type="button" class="text-link" @click="loadKeys">重试</button>
          </p>

          <div class="mcp-key-list">
            <div v-for="key in keys" :key="key.id" class="mcp-key-row">
              <div class="mcp-key-main">
                <div class="mcp-key-name-line">
                  <b class="mcp-key-name el">{{ key.name }}</b>
                  <span v-if="!key.is_active" class="bd">已停用</span>
                </div>
                <p class="mcp-key-prefix mono">{{ key.key_prefix }}…</p>
                <p class="mcp-key-meta t3">
                  <span>{{ keyScopeSummary(key.scopes) }}</span>
                  <span>最近使用：{{ keyLastUsedText(key.last_used_at) }}</span>
                  <span :class="{ warn: keyExpiryText(key.expires_at).expired }">
                    {{ keyExpiryText(key.expires_at).text }}
                  </span>
                </p>
              </div>
              <button
                type="button"
                class="btn sm dng mcp-revoke"
                :disabled="revokingId === key.id"
                @click="onRevokeClick(key)"
              >
                {{ revokeLabel(key.id) }}
              </button>
              <p
                v-if="revokeError && revokeError.id === key.id"
                class="control-inline-error mcp-key-error"
                role="alert"
              >
                {{ revokeError.message }}
              </p>
            </div>
          </div>
        </AsyncState>
      </div>
    </div>

    <div class="mcp-audit">
      <div class="mcp-subhead">
        <b class="mcp-subtitle">调用记录</b>
        <span class="s">只保留最近 5,000 条，旧记录自动裁剪</span>
      </div>

      <AsyncState
        :state="auditState"
        loading-title="正在加载调用记录"
        error-title="调用记录没有加载出来"
        :error-message="auditError ?? undefined"
        :retrying="auditLoading"
        skeleton="rows"
        :rows="3"
        @retry="loadAudit"
      >
        <template #empty>
          <div class="mcp-empty">
            <p class="t2">还没有调用记录</p>
            <p class="t3">助手第一次调用工具后，这里会显示时间、密钥、操作、结果和耗时。</p>
          </div>
        </template>

        <div class="mcp-audit-list" role="list">
          <div class="mcp-audit-row mcp-audit-head" aria-hidden="true">
            <span>时间</span>
            <span>密钥</span>
            <span>操作</span>
            <span>结果</span>
            <span class="mcp-audit-duration">耗时</span>
          </div>
          <div v-for="record in auditRecords" :key="record.id" class="mcp-audit-row" role="listitem">
            <span class="mcp-audit-time num t2">{{ formatDateTimeSeconds(record.created_at) }}</span>
            <span class="mcp-audit-key el t2">{{ auditKeyName(record.key_id) }}</span>
            <span class="mcp-audit-action el">
              {{ mcpToolAction(record.tool_name).label }}
              <span v-if="mcpToolAction(record.tool_name).tool" class="mono t3 mcp-audit-tool">
                {{ mcpToolAction(record.tool_name).tool }}
              </span>
            </span>
            <span class="mcp-audit-status" :class="record.status === 'ok' ? 't2' : 'warn'">
              {{ auditStatusLabel(record.status) }}
            </span>
            <span class="mcp-audit-duration num t3">{{ record.duration_ms }} ms</span>
          </div>
        </div>
      </AsyncState>
    </div>

    <McpKeySheet
      v-model:open="keySheetOpen"
      :is-superuser="isSuperuser"
      @issued="onKeyIssued"
    />
  </section>
</template>
