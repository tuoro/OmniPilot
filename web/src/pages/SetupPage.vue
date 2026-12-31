<script setup lang="ts">
import { computed, nextTick, onMounted, ref } from 'vue'
import { RouterLink, useRouter } from 'vue-router'
import AmbientLight from '../components/shell/AmbientLight.vue'
import AppButton from '../components/AppButton.vue'
import AuthThemeToggle from '../components/AuthThemeToggle.vue'
import TextField from '../components/TextField.vue'
import { ApiError, errorMessage, extractFieldErrors } from '../api/client'
import { amb } from '../lib/ambient'
import { AUTH_AMBIENT } from '../lib/ambientArt'
import { useAuth } from '../stores/auth'

const API_KEY_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_'
const API_KEY_LENGTH = 32
const CONTROL_CHARS = /[\u0000-\u001F\u007F]/
const VISIBLE_ASCII = /^[\u0021-\u007E]+$/

const router = useRouter()
const { setupAdmin, initialized } = useAuth()

const username = ref('')
const password = ref('')
const confirm = ref('')
const apiKey = ref('')
const errors = ref({ username: '', password: '', confirm: '', apiKey: '' })
const formError = ref('')
const submitting = ref(false)
const apiKeyInput = ref<HTMLInputElement | null>(null)

const showLoginLink = computed(() => initialized.value)

function generateApiKey(): void {
  if (submitting.value) return
  try {
    const bytes = new Uint8Array(API_KEY_LENGTH)
    crypto.getRandomValues(bytes)
    let generated = ''
    for (const byte of bytes) generated += API_KEY_ALPHABET[byte & 63]
    apiKey.value = generated
    if (errors.value.apiKey) errors.value = { ...errors.value, apiKey: '' }
    void nextTick(() => {
      apiKeyInput.value?.focus()
      apiKeyInput.value?.select()
    })
  } catch {
    errors.value = {
      ...errors.value,
      apiKey: '当前浏览器无法生成安全随机数，请手动填写 API 密钥',
    }
  }
}

function validate(): boolean {
  const next = { username: '', password: '', confirm: '', apiKey: '' }
  const name = username.value.trim()
  if (!name) next.username = '请输入用户名'
  else if (Array.from(name).length > 50) next.username = '用户名长度须为 1 至 50 个字符'
  else if (CONTROL_CHARS.test(name)) next.username = '用户名不能包含控制字符'

  const passwordLength = Array.from(password.value).length
  if (passwordLength === 0) next.password = '请输入密码'
  else if (passwordLength < 8 || passwordLength > 128) {
    next.password = '密码长度须为 8 至 128 个字符'
  }

  if (!confirm.value) next.confirm = '请再次输入密码'
  else if (confirm.value !== password.value) next.confirm = '两次输入的密码不一致'

  const key = apiKey.value.trim()
  if (!key) next.apiKey = '请输入 API 密钥'
  else if (key.length < 16 || key.length > 256) {
    next.apiKey = 'API 密钥长度须为 16 至 256 位'
  } else if (!VISIBLE_ASCII.test(key)) {
    next.apiKey = 'API 密钥只能包含可见 ASCII 字符，不能有空格或中文'
  }

  errors.value = next
  return !next.username && !next.password && !next.confirm && !next.apiKey
}

function applyServerError(error: unknown): void {
  if (error instanceof ApiError && error.status === 422) {
    const fields = extractFieldErrors(error)
    const next = { username: '', password: '', confirm: '', apiKey: '' }
    let matched = false
    if (fields.name) {
      next.username = fields.name
      matched = true
    }
    if (fields.username) {
      next.username = next.username || fields.username
      matched = true
    }
    if (fields.password) {
      next.password = fields.password
      matched = true
    }
    if (fields.confirm_password) {
      next.confirm = fields.confirm_password
      matched = true
    }
    if (fields.api_key) {
      next.apiKey = fields.api_key
      matched = true
    }
    if (matched) {
      errors.value = next
      return
    }
  }
  formError.value = errorMessage(error, '首次设置没有完成，请稍后重试')
}

async function onSubmit(): Promise<void> {
  if (submitting.value) return
  formError.value = ''
  if (!validate()) return
  submitting.value = true
  try {
    await setupAdmin({
      username: username.value.trim(),
      password: password.value,
      confirm_password: confirm.value,
      api_key: apiKey.value.trim(),
    })
    await router.replace('/')
  } catch (error) {
    applyServerError(error)
  } finally {
    submitting.value = false
  }
}

onMounted(() => {
  document.title = '首次设置 · OmniPilot'
  amb(AUTH_AMBIENT, 0.34)
})
</script>

<template>
  <AmbientLight />
  <AuthThemeToggle />
  <div class="auth">
    <main class="auth-card glass pan" aria-labelledby="setup-title">
      <div class="brand auth-brand">
        <svg viewBox="0 0 32 32" aria-hidden="true">
          <circle
            cx="16"
            cy="16"
            r="13.200"
            fill="none"
            stroke="currentColor"
            stroke-width="2.600"
          />
          <path d="M5.100 20.900A12 12 0 0 0 26.900 11.100z" fill="currentColor" />
        </svg>
        <span>OmniPilot</span>
      </div>

      <h1 id="setup-title" class="auth-title">首次设置</h1>

      <form class="auth-form" novalidate @submit.prevent="onSubmit">
        <TextField
          v-model="username"
          label="用户名"
          name="username"
          autocomplete="username"
          :maxlength="50"
          :disabled="submitting"
          :error="errors.username"
        />
        <TextField
          v-model="password"
          label="密码"
          type="password"
          name="password"
          autocomplete="new-password"
          placeholder="8–128 位"
          :disabled="submitting"
          :error="errors.password"
        />
        <TextField
          v-model="confirm"
          label="确认密码"
          type="password"
          name="confirm_password"
          autocomplete="new-password"
          placeholder="再输入一次密码"
          :disabled="submitting"
          :error="errors.confirm"
        />

        <div class="field auth-key-field">
          <div class="auth-label-row">
            <label class="field-label" for="setup-api-key">API 密钥</label>
            <button
              class="auth-link"
              type="button"
              :disabled="submitting"
              @click="generateApiKey"
            >
              随机生成
            </button>
          </div>
          <div class="fld" :class="{ 'fld-invalid': errors.apiKey }">
            <input
              id="setup-api-key"
              ref="apiKeyInput"
              v-model="apiKey"
              name="api_key"
              type="text"
              autocomplete="off"
              autocapitalize="off"
              spellcheck="false"
              placeholder="16–256 位可见 ASCII 字符"
              :disabled="submitting"
              :aria-invalid="errors.apiKey ? 'true' : undefined"
              :aria-describedby="errors.apiKey ? 'setup-api-key-error' : undefined"
            />
          </div>
          <p v-if="errors.apiKey" id="setup-api-key-error" class="field-error" role="alert">
            {{ errors.apiKey }}
          </p>
        </div>

        <p v-if="formError" class="auth-alert" role="alert">{{ formError }}</p>

        <AppButton
          class="auth-submit"
          type="submit"
          variant="pri"
          label="完成设置"
          :state="submitting ? 'loading' : 'idle'"
          loading-text="正在设置"
        />
      </form>

      <p v-if="showLoginLink" class="auth-note">
        <RouterLink class="auth-link" :to="{ name: 'login' }">前往登录</RouterLink>
      </p>
    </main>
  </div>
</template>
