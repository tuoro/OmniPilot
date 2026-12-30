<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref, useId, watch } from 'vue'
import { errorMessage, mcpApi } from '../../api/client'
import type { CreateMcpKeyRequest, CreatedMcpKeyResponse } from '../../api/types'
import { MCP_SCOPES, copyText, defaultMcpScopes, visibleMcpScopes } from '../../lib/control'
import AppButton from '../AppButton.vue'
import Icon from '../Icon.vue'
import SegmentedControl from '../SegmentedControl.vue'
import Sheet from '../Sheet.vue'
import type { IconName } from '../Icon.vue'

const props = defineProps<{
  open: boolean
  isSuperuser: boolean
}>()

const emit = defineEmits<{
  'update:open': [value: boolean]
  issued: [key: CreatedMcpKeyResponse]
}>()

const uid = useId()
const nameId = `${uid}-name`
const nameInput = ref<HTMLInputElement | null>(null)

const name = ref('')
const selected = ref<string[]>([])
const expiry = ref('90')
const nameError = ref('')
const scopesError = ref('')
const formError = ref('')
const submitting = ref(false)
const issued = ref<CreatedMcpKeyResponse | null>(null)
const copyState = ref<'idle' | 'copied' | 'failed'>('idle')
let copyTimer: number | undefined
let session = 0

const expiryOptions = [
  { value: '30', label: '30 天' },
  { value: '90', label: '90 天' },
  { value: 'forever', label: '永久' },
]

const scopes = computed(() => visibleMcpScopes(props.isSuperuser))
const title = computed(() => (issued.value ? `${issued.value.name} 的密钥` : '签发密钥'))
const copyLabel = computed(() => {
  if (copyState.value === 'copied') return '已复制'
  if (copyState.value === 'failed') return '复制失败'
  return '复制密钥'
})
const copyIcon = computed<IconName>(() => {
  if (copyState.value === 'copied') return 'check'
  if (copyState.value === 'failed') return 'x'
  return 'copy'
})

function reset(): void {
  session += 1
  if (copyTimer !== undefined) {
    window.clearTimeout(copyTimer)
    copyTimer = undefined
  }
  name.value = ''
  selected.value = defaultMcpScopes(props.isSuperuser)
  expiry.value = '90'
  nameError.value = ''
  scopesError.value = ''
  formError.value = ''
  submitting.value = false
  issued.value = null
  copyState.value = 'idle'
  void nextTick(() => {
    if (props.open && issued.value === null) nameInput.value?.focus()
  })
}

watch(
  () => props.open,
  (open) => {
    if (open) reset()
  },
  { immediate: true },
)

function toggleScope(value: string): void {
  if (selected.value.includes(value)) {
    selected.value = selected.value.filter((entry) => entry !== value)
  } else {
    selected.value = [...selected.value, value]
  }
  if (selected.value.length > 0) scopesError.value = ''
  formError.value = ''
}

function onNameInput(): void {
  nameError.value = ''
  formError.value = ''
}

async function submit(): Promise<void> {
  if (submitting.value || issued.value) return
  nameError.value = ''
  scopesError.value = ''
  formError.value = ''
  const trimmed = name.value.trim()
  const missingName = trimmed.length === 0
  const missingScope = selected.value.length === 0
  if (missingName) nameError.value = '给密钥起个名字'
  if (missingScope) scopesError.value = '至少选一项权限'
  if (missingName || missingScope) {
    if (missingName) {
      await nextTick()
      nameInput.value?.focus()
    }
    return
  }

  const scopesToSend = MCP_SCOPES.filter(
    (scope) => selected.value.includes(scope.value) && (props.isSuperuser || !scope.adminOnly),
  ).map((scope) => scope.value)
  const payload: CreateMcpKeyRequest = { name: trimmed, scopes: scopesToSend }
  if (expiry.value === '30') payload.expires_in_days = 30
  else if (expiry.value === '90') payload.expires_in_days = 90

  const current = session
  submitting.value = true
  try {
    const created = await mcpApi.createKey(payload)
    if (current !== session) return
    issued.value = created
    emit('issued', created)
  } catch (error) {
    if (current === session) formError.value = errorMessage(error, '签发失败，请稍后重试')
  } finally {
    if (current === session) submitting.value = false
  }
}

async function copyRawKey(): Promise<void> {
  const key = issued.value?.raw_key
  if (!key) return
  const ok = await copyText(key)
  copyState.value = ok ? 'copied' : 'failed'
  if (copyTimer !== undefined) window.clearTimeout(copyTimer)
  copyTimer = window.setTimeout(() => {
    copyTimer = undefined
    copyState.value = 'idle'
  }, 1800)
}

function close(): void {
  emit('update:open', false)
}

function onSheetOpen(value: boolean): void {
  emit('update:open', value)
}

onBeforeUnmount(() => {
  if (copyTimer !== undefined) window.clearTimeout(copyTimer)
})
</script>

<template>
  <Sheet :open="open" :ariaLabel="title" panel-class="key-sheet" @update:open="onSheetOpen">
    <template v-if="issued">
      <h3>{{ issued.name }} 的密钥</h3>
      <p class="d0">只显示这一次，关闭后无法再查看。它已经填进了左侧的接入配置。</p>
      <pre class="key-raw mono">{{ issued.raw_key }}</pre>
      <div class="key-success-actions">
        <AppButton :label="copyLabel" :icon="copyIcon" variant="pri" @click="copyRawKey" />
        <AppButton label="完成" variant="sec" @click="close" />
      </div>
    </template>

    <template v-else>
      <h3>签发密钥</h3>
      <p class="d0">默认只读。需要让助手推送下载或创建追更时，再打开对应的写入权限。</p>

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
            placeholder="例如 Claude Desktop"
            @input="onNameInput"
          />
        </div>
        <p v-if="nameError" class="field-error" role="alert">{{ nameError }}</p>
      </div>

      <div class="field key-scope-field">
        <span class="field-label">权限</span>
        <div class="scope-grid" role="group" aria-label="密钥权限">
          <button
            v-for="scope in scopes"
            :key="scope.value"
            type="button"
            class="scope-option"
            :class="{ on: selected.includes(scope.value) }"
            :aria-pressed="selected.includes(scope.value)"
            @click="toggleScope(scope.value)"
          >
            <span class="scope-check" aria-hidden="true"><Icon name="check" /></span>
            <span class="scope-text">
              <span>{{ scope.label }}</span>
              <small class="mono">{{ scope.value }}</small>
            </span>
          </button>
        </div>
        <p v-if="scopesError" class="field-error" role="alert">{{ scopesError }}</p>
      </div>

      <div class="field">
        <span class="field-label">有效期</span>
        <SegmentedControl v-model="expiry" :options="expiryOptions" ariaLabel="密钥有效期" />
      </div>

      <p v-if="formError" class="control-inline-error" role="alert">{{ formError }}</p>

      <div class="key-form-actions">
        <AppButton label="取消" variant="sec" :disabled="submitting" @click="close" />
        <AppButton
          label="签发密钥"
          variant="pri"
          :state="submitting ? 'loading' : 'idle'"
          loading-text="签发中…"
          @click="submit"
        />
      </div>
    </template>
  </Sheet>
</template>
