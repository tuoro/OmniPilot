<script setup lang="ts">
import { onMounted, reactive, ref } from 'vue'
import { errorMessage, extractFieldErrors, systemApi } from '../../api/client'
import AsyncState from '../AsyncState.vue'
import TextField from '../TextField.vue'
import ToggleSwitch from '../ToggleSwitch.vue'
import SettingLine from './SettingLine.vue'

export interface SettingDef {
  key: string
  label: string
  /** 没填写时显示的内容，例如「默认地址」。 */
  fallback: string
  hint?: string
  placeholder?: string
  secret?: boolean
  toggle?: boolean
}

const props = defineProps<{ title: string; note: string; items: readonly SettingDef[] }>()

interface Row {
  configured: boolean
  value: string
  draft: string
  on: boolean
  busy: 'save' | 'clear' | null
  error: string
}

const rows = reactive<Record<string, Row>>({})
const openKey = ref<string | null>(null)
const state = ref<'loading' | 'error' | 'ready'>('loading')
const loadError = ref('')

function asText(value: unknown): string {
  if (Array.isArray(value)) return value.filter((item) => typeof item === 'string').join(', ')
  return typeof value === 'string' ? value : ''
}

function setRow(def: SettingDef, configured: boolean, value: unknown): void {
  rows[def.key] = {
    configured,
    value: def.secret ? '' : asText(value),
    draft: def.secret ? '' : asText(value),
    on: value === true,
    busy: null,
    error: '',
  }
}

async function load(): Promise<void> {
  state.value = 'loading'
  try {
    const { items } = await systemApi.listSettings()
    for (const def of props.items) {
      const setting = items.find((item) => item.key === def.key)
      setRow(def, setting?.configured ?? false, setting?.value)
    }
    state.value = 'ready'
  } catch (error) {
    loadError.value = errorMessage(error, '设置没有读出来')
    state.value = 'error'
  }
}

function valueText(def: SettingDef): string {
  const row = rows[def.key]
  if (!row?.configured) return def.fallback
  return def.secret ? '已填写' : row.value || def.fallback
}

function toggleOpen(def: SettingDef): void {
  const row = rows[def.key]
  if (!row || row.busy) return
  row.draft = row.value
  row.error = ''
  openKey.value = openKey.value === def.key ? null : def.key
}

async function write(
  def: SettingDef,
  busy: 'save' | 'clear',
  send: () => Promise<unknown>,
  done: () => void,
): Promise<void> {
  const row = rows[def.key]
  if (!row || row.busy) return
  row.busy = busy
  row.error = ''
  try {
    await send()
    done()
    if (openKey.value === def.key) openKey.value = null
  } catch (error) {
    const fields = extractFieldErrors(error)
    row.error = fields.value ?? Object.values(fields)[0] ?? errorMessage(error, '没有保存成功')
  } finally {
    row.busy = null
  }
}

function save(def: SettingDef): void {
  const row = rows[def.key]
  if (!row) return
  const value = row.draft.trim()
  if (!value) {
    row.error = row.configured ? '要恢复默认，请点「清除」' : '填写内容后再保存'
    return
  }
  void write(def, 'save', () => systemApi.putSetting(def.key, value), () => {
    row.configured = true
    row.value = def.secret ? '' : value
    row.draft = row.value
  })
}

function clear(def: SettingDef): void {
  void write(def, 'clear', () => systemApi.deleteSetting(def.key), () => setRow(def, false, null))
}

function setToggle(def: SettingDef, next: boolean): void {
  const row = rows[def.key]
  if (!row) return
  void write(def, 'save', () => systemApi.putSetting(def.key, next), () => {
    row.configured = true
    row.on = next
  })
}

onMounted(() => void load())
</script>

<template>
  <section class="sct" :aria-label="title">
    <div class="sh">
      <h2>{{ title }}</h2>
      <span class="s">{{ note }}</span>
    </div>
    <AsyncState
      :state="state"
      :loading-title="`正在读取${title}设置`"
      :error-title="`${title}设置没有读出来`"
      :error-message="loadError"
      skeleton="rows"
      :rows="items.length"
      @retry="load"
    >
      <div class="admin-list">
        <template v-for="def in items" :key="def.key">
          <template v-if="rows[def.key]">
            <div v-if="def.toggle" class="setting-row">
              <div class="setting-line">
                <span class="setting-label">{{ def.label }}</span>
                <ToggleSwitch
                  :model-value="rows[def.key]!.on"
                  :ariaLabel="def.label"
                  :disabled="rows[def.key]!.busy !== null"
                  @update:model-value="(next: boolean) => setToggle(def, next)"
                />
              </div>
              <p v-if="rows[def.key]!.error" class="admin-hint warn" role="alert">
                {{ rows[def.key]!.error }}
              </p>
            </div>
            <SettingLine
              v-else
              :label="def.label"
              :value="valueText(def)"
              :action="rows[def.key]!.configured ? '修改' : '填写'"
              :open="openKey === def.key"
              :busy="rows[def.key]!.busy"
              :hint="def.hint"
              :clear-label="rows[def.key]!.configured ? '清除' : undefined"
              @toggle="toggleOpen(def)"
              @save="save(def)"
              @clear="clear(def)"
            >
              <TextField
                v-model="rows[def.key]!.draft"
                :type="def.secret ? 'password' : 'text'"
                :aria-label="def.label"
                :placeholder="def.placeholder ?? ''"
                :error="rows[def.key]!.error || undefined"
                @update:model-value="rows[def.key]!.error = ''"
              />
            </SettingLine>
          </template>
        </template>
      </div>
    </AsyncState>
  </section>
</template>
