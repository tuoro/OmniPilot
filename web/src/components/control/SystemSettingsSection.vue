<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { errorMessage, extractFieldErrors, isApiError, systemApi } from '../../api/client'
import type { SystemSetting } from '../../api/types'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import Badge from '../Badge.vue'
import TextField from '../TextField.vue'
import ToggleSwitch from '../ToggleSwitch.vue'

type SettingKind = 'text' | 'bool'

interface SettingDef {
  key: string
  label: string
  description: string
  kind: SettingKind
  sensitive: boolean
  placeholder?: string
}

interface SettingGroup {
  title: string
  note: string
  items: readonly SettingDef[]
}

interface SettingState {
  loaded: boolean
  loadError: boolean
  configured: boolean
  input: string
  boolValue: boolean
  error: string
  note: string
  saving: boolean
  clearing: boolean
  clearOpen: boolean
}

const SETTING_GROUPS: readonly SettingGroup[] = [
  {
    title: 'TMDB',
    note: '用于搜索和刮削影片资料。',
    items: [
      {
        key: 'tmdb.api_key',
        label: 'API Key',
        description: 'TMDB API Key；已配置后只显示「已配置」，留空不会修改。',
        kind: 'text',
        sensitive: true,
        placeholder: '填写 TMDB API Key',
      },
      {
        key: 'tmdb.base_url',
        label: 'API 地址',
        description: 'TMDB API 基地址，留空使用默认 https://api.themoviedb.org/3。',
        kind: 'text',
        sensitive: false,
        placeholder: 'https://api.themoviedb.org/3',
      },
    ],
  },
  {
    title: '豆瓣',
    note: '豆瓣数据源配置。',
    items: [
      {
        key: 'douban.base_url',
        label: 'API 地址',
        description: '豆瓣 API 基地址，留空使用默认 https://frodo.douban.com/api/v2。',
        kind: 'text',
        sensitive: false,
        placeholder: 'https://frodo.douban.com/api/v2',
      },
      {
        key: 'douban.enabled',
        label: '启用豆瓣',
        description: '开启后搜索和识别会使用豆瓣数据源。',
        kind: 'bool',
        sensitive: false,
      },
    ],
  },
  {
    title: 'CookieCloud',
    note: '从 CookieCloud 同步站点 Cookie；主机地址与黑名单是公开配置，密钥和密码会加密保存。',
    items: [
      {
        key: 'cookiecloud.host',
        label: '服务地址',
        description: 'CookieCloud 服务地址，例如 https://cookiecloud.example.com。',
        kind: 'text',
        sensitive: false,
        placeholder: 'https://cookiecloud.example.com',
      },
      {
        key: 'cookiecloud.key',
        label: 'Key',
        description: 'CookieCloud 的 Key；已配置后只显示「已配置」，留空不会修改。',
        kind: 'text',
        sensitive: true,
        placeholder: '填写 CookieCloud Key',
      },
      {
        key: 'cookiecloud.password',
        label: '密码',
        description: 'CookieCloud 密码；已配置后只显示「已配置」，留空不会修改。',
        kind: 'text',
        sensitive: true,
        placeholder: '填写 CookieCloud 密码',
      },
      {
        key: 'cookiecloud.blacklist',
        label: '域名黑名单',
        description: '同步时跳过的域名列表，多个域名用逗号分隔。',
        kind: 'text',
        sensitive: false,
        placeholder: 'example.com, another.com',
      },
    ],
  },
  {
    title: '音乐',
    note: 'TheAudioDB 用于补全音乐封面与简介。',
    items: [
      {
        key: 'music.theaudiodb_api_key',
        label: 'TheAudioDB API Key',
        description: 'TheAudioDB API Key；已配置后只显示「已配置」，留空不会修改。',
        kind: 'text',
        sensitive: true,
        placeholder: '填写 TheAudioDB API Key',
      },
    ],
  },
  {
    title: '认证',
    note: '外部脚本和插件调用 REST / MCP 时使用的 API Token；清除后外部调用会立即失效。',
    items: [
      {
        key: 'auth.api_token',
        label: 'API Token',
        description: '16 至 256 个 ASCII 字符，不能包含空白；已配置后只显示「已配置」，留空不会修改。',
        kind: 'text',
        sensitive: true,
        placeholder: '填写新的 API Token',
      },
    ],
  },
]

const ALL_SETTINGS: readonly SettingDef[] = SETTING_GROUPS.flatMap((group) => group.items)

const states = reactive<Record<string, SettingState>>({})
for (const def of ALL_SETTINGS) {
  states[def.key] = {
    loaded: false,
    loadError: false,
    configured: false,
    input: '',
    boolValue: false,
    error: '',
    note: '',
    saving: false,
    clearing: false,
    clearOpen: false,
  }
}

const loading = ref(true)

function settingError(error: unknown): string {
  const errors = extractFieldErrors(error)
  const message = errors.value ?? errors.form ?? Object.values(errors)[0]
  if (message) return message
  return errorMessage(error, '系统设置没有保存成功')
}

function applySetting(def: SettingDef, setting: SystemSetting): void {
  const state = states[def.key]
  if (!state) return
  state.loaded = true
  state.loadError = false
  state.configured = setting.configured
  state.error = ''
  if (def.kind === 'bool') {
    state.boolValue = setting.value === true
  } else if (def.sensitive) {
    state.input = ''
  } else if (typeof setting.value === 'string') {
    state.input = setting.value
  } else if (Array.isArray(setting.value)) {
    state.input = setting.value
      .filter((item): item is string => typeof item === 'string')
      .join(', ')
  } else if (setting.value === null || setting.value === undefined) {
    state.input = ''
  } else {
    state.input = String(setting.value)
  }
}

async function loadOne(def: SettingDef): Promise<void> {
  const state = states[def.key]
  if (!state) return
  state.loadError = false
  try {
    applySetting(def, await systemApi.getSetting(def.key))
  } catch (error) {
    if (isApiError(error) && error.status === 404) {
      applySetting(def, { key: def.key, value: null, sensitive: def.sensitive, configured: false })
      return
    }
    state.loadError = true
    state.error = errorMessage(error, '读取失败')
  }
}

async function loadAll(): Promise<void> {
  loading.value = true
  try {
    const { items } = await systemApi.listSettings()
    const byKey = new Map(items.map((item) => [item.key, item]))
    for (const def of ALL_SETTINGS) {
      const state = states[def.key]
      if (!state) continue
      const setting = byKey.get(def.key)
      if (setting) {
        applySetting(def, setting)
      } else {
        // 未配置的键不会出现在批量结果里，保持单键 GET 的 404 契约。
        applySetting(def, { key: def.key, value: null, sensitive: def.sensitive, configured: false })
      }
    }
  } catch (error) {
    for (const def of ALL_SETTINGS) {
      const state = states[def.key]
      if (!state) continue
      state.loadError = true
      state.error = errorMessage(error, '读取失败')
    }
  } finally {
    loading.value = false
  }
}

const ready = computed(() => !loading.value)

function setBool(def: SettingDef, value: boolean): void {
  const state = states[def.key]
  if (state) state.boolValue = value
}

function setInput(def: SettingDef, value: string): void {
  const state = states[def.key]
  if (state) state.input = value
}

function placeholderFor(def: SettingDef): string {
  const state = states[def.key]
  if (!state) return ''
  if (def.sensitive) return state.configured ? '不修改就留空' : (def.placeholder ?? '填写后保存')
  return def.placeholder ?? ''
}

async function save(def: SettingDef): Promise<void> {
  const state = states[def.key]
  if (!state || state.saving || state.clearing) return
  state.error = ''
  state.note = ''
  if (def.kind === 'bool') {
    state.saving = true
    try {
      await systemApi.putSetting(def.key, state.boolValue)
      state.configured = true
      state.note = '已保存'
    } catch (error) {
      state.error = settingError(error)
    } finally {
      state.saving = false
    }
    return
  }
  const value = state.input.trim()
  if (!value) {
    if (def.sensitive) {
      if (state.configured) {
        state.note = '留空不会修改，没有发送请求'
        return
      }
      state.error = '填写内容后再保存'
      return
    }
    state.error = '填写内容后再保存'
    return
  }
  state.saving = true
  try {
    await systemApi.putSetting(def.key, value)
    state.configured = true
    state.note = '已保存'
    if (def.sensitive) state.input = ''
  } catch (error) {
    state.error = settingError(error)
  } finally {
    state.saving = false
  }
}

function toggleClear(def: SettingDef): void {
  const state = states[def.key]
  if (!state || state.saving || state.clearing) return
  state.error = ''
  state.note = ''
  state.clearOpen = !state.clearOpen
}

async function confirmClear(def: SettingDef): Promise<void> {
  const state = states[def.key]
  if (!state || state.clearing || state.saving) return
  state.clearing = true
  state.error = ''
  state.note = ''
  try {
    await systemApi.deleteSetting(def.key)
    state.configured = false
    state.input = ''
    state.boolValue = false
    state.clearOpen = false
    state.note = '已清除'
  } catch (error) {
    state.error = settingError(error)
  } finally {
    state.clearing = false
  }
}

onMounted(() => {
  void loadAll()
})
</script>

<template>
  <section class="sct control-settings" aria-label="系统设置">
    <div class="section-head">
      <div class="sh">
        <h2>系统设置</h2>
        <span class="s">常用后端配置项；敏感项只显示是否已配置</span>
      </div>
    </div>

    <AsyncState
      :state="ready ? 'ready' : 'loading'"
      loading-title="正在读取系统设置"
      skeleton="rows"
      :rows="5"
    >
      <div v-for="group in SETTING_GROUPS" :key="group.title" class="settings-group">
        <h3 class="settings-group-title">{{ group.title }}</h3>
        <p class="settings-group-note">{{ group.note }}</p>
        <div class="admin-list">
          <div v-for="def in group.items" :key="def.key" class="setting-row">
            <div class="setting-head">
              <span class="setting-label">{{ def.label }}</span>
              <span class="setting-key mono">{{ def.key }}</span>
              <Badge v-if="states[def.key]?.configured" label="已配置" />
            </div>
            <p class="setting-desc">{{ def.description }}</p>

            <template v-if="states[def.key]">
              <div v-if="states[def.key]?.loadError" class="admin-hint bad">
                读取失败：{{ states[def.key]?.error }}
                <button type="button" class="admin-link" @click="loadOne(def)">重新读取</button>
              </div>

              <template v-else>
                <div class="setting-controls">
                  <div v-if="def.kind === 'bool'" class="setting-toggle">
                    <ToggleSwitch
                      :model-value="states[def.key]?.boolValue ?? false"
                      :ariaLabel="def.label"
                      @update:model-value="(value: boolean) => setBool(def, value)"
                    />
                    <span>{{ states[def.key]?.boolValue ? '已启用' : '已停用' }}</span>
                  </div>
                  <TextField
                    v-else
                    :model-value="states[def.key]?.input ?? ''"
                    :type="def.sensitive ? 'password' : 'text'"
                    :placeholder="placeholderFor(def)"
                    :error="states[def.key]?.error || undefined"
                    @update:model-value="(value: string) => setInput(def, value)"
                  />

                  <AppButton
                    label="保存"
                    variant="sec"
                    size="xs"
                    :state="states[def.key]?.saving ? 'loading' : 'idle'"
                    loading-text="保存中…"
                    :disabled="states[def.key]?.clearing === true"
                    @click="save(def)"
                  />
                  <div v-if="states[def.key]?.configured" class="setting-clear">
                    <AppButton
                      label="清除"
                      variant="dng"
                      size="xs"
                      :disabled="states[def.key]?.saving === true || states[def.key]?.clearing === true"
                      @click="toggleClear(def)"
                    />
                    <div v-if="states[def.key]?.clearOpen" class="setting-clear-panel">
                      <p class="setting-clear-text">
                        清除这个配置项后，相关功能会回退到环境变量或默认值。
                      </p>
                      <div class="setting-clear-actions">
                        <AppButton
                          label="取消"
                          variant="sec"
                          size="xs"
                          :disabled="states[def.key]?.clearing === true"
                          @click="toggleClear(def)"
                        />
                        <AppButton
                          label="确认清除"
                          variant="dng"
                          size="xs"
                          :state="states[def.key]?.clearing ? 'loading' : 'idle'"
                          loading-text="清除中…"
                          @click="confirmClear(def)"
                        />
                      </div>
                    </div>
                  </div>
                </div>

                <p
                  v-if="def.kind === 'bool' && states[def.key]?.error"
                  class="field-error"
                  role="alert"
                >
                  {{ states[def.key]?.error }}
                </p>
                <p v-if="states[def.key]?.note" class="admin-hint good" role="status">
                  {{ states[def.key]?.note }}
                </p>
              </template>
            </template>
          </div>
        </div>
      </div>
    </AsyncState>
  </section>
</template>
