<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import AmbientLight from '../components/shell/AmbientLight.vue'
import AppButton from '../components/AppButton.vue'
import AuthThemeToggle from '../components/AuthThemeToggle.vue'
import TextField from '../components/TextField.vue'
import { ApiError, errorMessage, extractFieldErrors } from '../api/client'
import { amb } from '../lib/ambient'
import { AUTH_AMBIENT } from '../lib/ambientArt'
import { sanitizeRedirect } from '../lib/redirect'
import { bootstrapAuth, useAuth } from '../stores/auth'

const route = useRoute()
const router = useRouter()
const { login, bootError } = useAuth()

const username = ref('')
const password = ref('')
const errors = ref({ username: '', password: '' })
const formError = ref('')
const submitting = ref(false)
const rateLimitSeconds = ref(0)
const retryingBoot = ref(false)
let countdownTimer: number | undefined

const bootOffline = computed(() => bootError.value !== null)
const alertText = computed(() =>
  rateLimitSeconds.value > 0 ? `请 ${rateLimitSeconds.value} 秒后再试` : formError.value,
)
const submitDisabled = computed(() => submitting.value || rateLimitSeconds.value > 0)

function clearCountdown(): void {
  if (countdownTimer !== undefined) {
    window.clearInterval(countdownTimer)
    countdownTimer = undefined
  }
}

function startCountdown(seconds: number): void {
  clearCountdown()
  rateLimitSeconds.value = Math.max(1, Math.ceil(seconds))
  countdownTimer = window.setInterval(() => {
    if (rateLimitSeconds.value <= 1) {
      rateLimitSeconds.value = 0
      clearCountdown()
      return
    }
    rateLimitSeconds.value -= 1
  }, 1000)
}

function validate(): boolean {
  const next = { username: '', password: '' }
  if (!username.value.trim()) next.username = '请输入用户名'
  if (!password.value) next.password = '请输入密码'
  errors.value = next
  return !next.username && !next.password
}

async function onSubmit(): Promise<void> {
  if (submitDisabled.value) return
  formError.value = ''
  if (!validate()) return
  submitting.value = true
  try {
    await login({
      username: username.value.trim(),
      password: password.value,
    })
    const target = sanitizeRedirect(route.query.redirect) ?? '/'
    await router.replace(target)
  } catch (error) {
    if (error instanceof ApiError) {
      if (error.code === 'mfa_required') {
        formError.value = '这个账号开启了两步验证，暂时不支持登录'
        return
      }
      if (error.status === 429) {
        startCountdown(error.retryAfter ?? 30)
        return
      }
      if (error.status === 422) {
        const fields = extractFieldErrors(error)
        const next = {
          username: fields.username ?? fields.name ?? '',
          password: fields.password ?? '',
        }
        if (next.username || next.password) {
          errors.value = next
          return
        }
      }
    }
    formError.value = errorMessage(error, '登录没有成功，请稍后重试')
  } finally {
    submitting.value = false
  }
}

async function onRetryBoot(): Promise<void> {
  if (retryingBoot.value) return
  retryingBoot.value = true
  formError.value = ''
  try {
    const result = await bootstrapAuth()
    if (result === 'setup') {
      await router.replace({ name: 'setup' })
      return
    }
    if (result === 'authenticated') {
      await router.replace(sanitizeRedirect(route.query.redirect) ?? '/')
    }
  } finally {
    retryingBoot.value = false
  }
}

function onBrowserOnline(): void {
  if (bootOffline.value) void onRetryBoot()
}

onMounted(() => {
  document.title = '登录 · OmniPilot'
  amb(AUTH_AMBIENT, 0.34)
  window.addEventListener('online', onBrowserOnline)
})

onBeforeUnmount(() => {
  window.removeEventListener('online', onBrowserOnline)
  clearCountdown()
})
</script>

<template>
  <AmbientLight />
  <AuthThemeToggle />
  <div class="auth">
    <main class="auth-card glass pan" aria-labelledby="login-title">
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

      <h1 id="login-title" class="auth-title">登录</h1>

      <div v-if="bootOffline" class="auth-alert" role="alert">
        <p>{{ bootError }}</p>
        <AppButton
          label="重试连接"
          variant="sec"
          size="sm"
          :state="retryingBoot ? 'loading' : 'idle'"
          loading-text="正在连接"
          @click="onRetryBoot"
        />
      </div>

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
          autocomplete="current-password"
          :maxlength="128"
          :disabled="submitting"
          :error="errors.password"
        />

        <p v-if="alertText" class="auth-alert" role="alert">{{ alertText }}</p>

        <AppButton
          class="auth-submit"
          type="submit"
          variant="pri"
          :label="rateLimitSeconds > 0 ? `请 ${rateLimitSeconds} 秒后再试` : '登录'"
          :state="submitting ? 'loading' : 'idle'"
          loading-text="正在登录"
          :disabled="submitDisabled"
        />
      </form>
    </main>
  </div>
</template>
