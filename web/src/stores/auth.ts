/**
 * 认证会话 store（单例）。
 *
 * 职责：本地会话持久化、启动时校验（初始化状态 + token）、登录/首次设置/退出、
 * 引擎健康与进程指标、以及把 token/401/离线钩子安装到 api/client。
 *
 * 与路由解耦：401/退出时通过 `setAuthNavigator` 注册的导航器跳转，由 router 注册。
 */

import { computed, ref } from 'vue'
import {
  ApiError,
  authApi,
  configureApi,
  errorMessage,
  systemApi,
  usersApi,
} from '../api/client'
import type {
  InitializationRequest,
  LoginRequest,
  SystemInfo,
  SystemMetricsResponse,
  User,
} from '../api/types'
import { currentLocationPath, isAuthPath, sanitizeRedirect } from '../lib/redirect'
import { resetSessionState } from './session'

const SESSION_STORAGE_KEY = 'omnipilot.auth.session'

interface StoredSession {
  token: string
  expiresAt: number
  user: User
}

export type AuthBootResult = 'setup' | 'authenticated' | 'anonymous' | 'offline'

export interface AuthNavigationTarget {
  /** 要前往的认证页。 */
  target: 'login' | 'setup'
  /** 登录后要跳回的站内路径（已校验）。 */
  redirect?: string
}

export type AuthNavigator = (target: AuthNavigationTarget) => void

const token = ref<string | null>(null)
/** 本地过期时间（Unix 毫秒）；仅用于启动时快速判断，真正失效以 401 为准。 */
const expiresAt = ref<number | null>(null)
const user = ref<User | null>(null)
const initialized = ref(false)
const authReady = ref(false)
const engineOnline = ref<boolean | null>(null)
const systemInfo = ref<SystemInfo | null>(null)
const systemMetrics = ref<SystemMetricsResponse | null>(null)
const bootError = ref<string | null>(null)

let authNavigator: AuthNavigator | null = null
let bootstrapPromise: Promise<AuthBootResult> | null = null
let healthPromise: Promise<void> | null = null
let healthInFlight = false
let logoutPromise: Promise<void> | null = null
let expiryTimer: number | undefined
/** setTimeout 可接受的最大延迟（约 24.8 天）。 */
const MAX_TIMEOUT_MS = 2_147_000_000
/** 会话代次：登录/清空会话时递增，用于丢弃跨会话的过期异步响应。 */
let sessionEpoch = 0

const isAuthenticated = computed(() => token.value !== null && user.value !== null)
const isSuperuser = computed(() => user.value?.is_superuser === true)
const userInitial = computed(() => {
  const name = user.value?.name.trim() ?? ''
  const first = Array.from(name)[0]
  return first ? first.toUpperCase() : '?'
})
const userRoleLabel = computed(() => {
  if (!user.value) return '未登录'
  return user.value.is_superuser ? '管理员' : '普通成员'
})
const engineVersion = computed(
  () => systemMetrics.value?.version ?? systemInfo.value?.version ?? '',
)
const residentMemoryMb = computed(() => {
  const bytes = systemMetrics.value?.rss_bytes
  if (typeof bytes !== 'number' || !Number.isFinite(bytes) || bytes < 0) return null
  return bytes / (1024 * 1024)
})
const uptimeSeconds = computed(() => {
  const seconds = systemMetrics.value?.uptime_secs
  if (typeof seconds !== 'number' || !Number.isFinite(seconds) || seconds < 0) return null
  return seconds
})
const engineStatusLabel = computed(() => {
  if (engineOnline.value === null) return '正在检查引擎'
  return engineOnline.value ? '引擎运行正常' : '引擎连接异常'
})

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isNullableString(value: unknown): value is string | null {
  return value === null || typeof value === 'string'
}

function isUser(value: unknown): value is User {
  if (!isRecord(value)) return false
  return (
    typeof value.id === 'number' &&
    typeof value.name === 'string' &&
    isNullableString(value.email) &&
    typeof value.is_active === 'boolean' &&
    typeof value.is_superuser === 'boolean' &&
    isNullableString(value.avatar) &&
    typeof value.is_otp === 'boolean'
  )
}

function isStoredSession(value: unknown): value is StoredSession {
  if (!isRecord(value)) return false
  return (
    typeof value.token === 'string' &&
    value.token.length > 0 &&
    typeof value.expiresAt === 'number' &&
    Number.isFinite(value.expiresAt) &&
    isUser(value.user)
  )
}

function readStoredSession(): StoredSession | null {
  if (typeof localStorage === 'undefined') return null
  try {
    const raw = localStorage.getItem(SESSION_STORAGE_KEY)
    if (!raw) return null
    const parsed: unknown = JSON.parse(raw)
    if (!isStoredSession(parsed)) {
      localStorage.removeItem(SESSION_STORAGE_KEY)
      return null
    }
    return parsed
  } catch {
    return null
  }
}

function persistSession(): void {
  if (!token.value || !user.value || expiresAt.value === null) return
  if (typeof localStorage === 'undefined') return
  const session: StoredSession = { token: token.value, expiresAt: expiresAt.value, user: user.value }
  try {
    localStorage.setItem(SESSION_STORAGE_KEY, JSON.stringify(session))
  } catch {
    // 隐私模式或配额不足时只保留内存会话。
  }
}

function clearStoredSession(expectedToken: string | null = null): void {
  if (typeof localStorage === 'undefined') return
  try {
    if (expectedToken) {
      const raw = localStorage.getItem(SESSION_STORAGE_KEY)
      if (raw) {
        const parsed: unknown = JSON.parse(raw)
        // 另一个标签页可能已登录新账号；旧会话的 401/登出不能清掉它写下的新会话。
        if (isRecord(parsed) && typeof parsed.token === 'string' && parsed.token !== expectedToken) return
      }
    }
    localStorage.removeItem(SESSION_STORAGE_KEY)
  } catch {
    // 忽略存储不可用。
  }
}

function clearExpiryTimer(): void {
  if (expiryTimer !== undefined) {
    window.clearTimeout(expiryTimer)
    expiryTimer = undefined
  }
}

/** 令牌到期时主动回登录页（401 仍是最终权威）。 */
function scheduleExpiry(): void {
  clearExpiryTimer()
  if (typeof window === 'undefined' || expiresAt.value === null) return
  const delay = expiresAt.value - Date.now()
  if (delay <= 0 || delay > MAX_TIMEOUT_MS) return
  expiryTimer = window.setTimeout(() => {
    expiryTimer = undefined
    if (expiresAt.value !== null && expiresAt.value <= Date.now()) handleUnauthorized()
  }, delay)
}

function applySession(session: StoredSession): void {
  sessionEpoch += 1
  token.value = session.token
  expiresAt.value = session.expiresAt
  user.value = session.user
  scheduleExpiry()
}

function clearSessionInternal(): void {
  const previousToken = token.value
  sessionEpoch += 1
  clearExpiryTimer()
  token.value = null
  expiresAt.value = null
  user.value = null
  systemMetrics.value = null
  clearStoredSession(previousToken)
  resetSessionState()
}

export function setAuthNavigator(navigator: AuthNavigator | null): void {
  authNavigator = navigator
}

function navigateToLogin(redirect?: string): void {
  if (authNavigator) {
    authNavigator({ target: 'login', redirect })
    return
  }
  if (typeof window !== 'undefined') window.location.assign('/login')
}

function navigateToSetup(): void {
  if (authNavigator) {
    authNavigator({ target: 'setup' })
    return
  }
  if (typeof window !== 'undefined') window.location.assign('/setup')
}

/** 401 统一入口：清空本地会话，并带着当前站内路径回登录页（登录页自身除外）。 */
export function handleUnauthorized(): void {
  const hadSession = token.value !== null || user.value !== null
  clearSessionInternal()
  if (!hadSession) return
  const location = currentLocationPath()
  const safe = sanitizeRedirect(location)
  const redirect = safe && !isAuthPath(location) && safe !== '/' ? safe : undefined
  navigateToLogin(redirect)
  // 启动时初始化状态未知的话，既然服务器已经能返回 401，顺手重新确认初始化状态。
  if (bootError.value !== null) void reconcileAfterReconnect()
}

export async function refreshSystemInfo(): Promise<void> {
  try {
    systemInfo.value = await systemApi.info({ skipAuthRedirect: true })
  } catch {
    // 保留上一次已知的版本信息。
  }
}

export async function refreshSystemMetrics(): Promise<void> {
  if (!isAuthenticated.value) {
    systemMetrics.value = null
    return
  }
  const epoch = sessionEpoch
  const requestToken = token.value
  try {
    const metrics = await systemApi.metrics({ skipAuthRedirect: true })
    if (epoch !== sessionEpoch || token.value !== requestToken) return
    systemMetrics.value = metrics
  } catch (error) {
    if (epoch !== sessionEpoch || token.value !== requestToken) return
    if (error instanceof ApiError) {
      if (error.status === 404) {
        // 旧版后端没有 /system/metrics：优雅降级为 null。
        systemMetrics.value = null
        return
      }
      if (error.status === 401) {
        handleUnauthorized()
        return
      }
    }
    // 断线或其它错误保留上一次的值，恢复后自动更新。
  }
}

async function refreshSnapshot(silent = false): Promise<void> {
  healthInFlight = true
  if (!silent) engineOnline.value = null
  try {
    const health = systemApi.ready({ skipAuthRedirect: true }).then(
      () => true,
      () => false,
    )
    const [online] = await Promise.all([health, refreshSystemInfo(), refreshSystemMetrics()])
    engineOnline.value = online
    if (online && bootError.value !== null) void reconcileAfterReconnect()
  } finally {
    healthInFlight = false
  }
}

let reconcilePromise: Promise<void> | null = null

/** 离线启动后引擎恢复：重新确认初始化状态并校验会话，清掉启动错误。 */
async function reconcileAfterReconnect(): Promise<void> {
  if (bootError.value === null) return
  if (reconcilePromise) return reconcilePromise
  reconcilePromise = (async () => {
    const epoch = sessionEpoch
    try {
      const status = await authApi.getInitialization({ skipAuthRedirect: true })
      if (epoch !== sessionEpoch) return
      initialized.value = status.initialized
      bootError.value = null
    } catch {
      return
    }
    if (!initialized.value) {
      clearSessionInternal()
      navigateToSetup()
      return
    }
    if (!isAuthenticated.value) return
    try {
      const me = await usersApi.me({ skipAuthRedirect: true })
      if (epoch !== sessionEpoch) return
      user.value = me
      persistSession()
    } catch (error) {
      if (epoch !== sessionEpoch) return
      if (error instanceof ApiError && (error.status === 401 || error.status === 403)) {
        handleUnauthorized()
      }
    }
  })().finally(() => {
    reconcilePromise = null
  })
  return reconcilePromise
}

/** 检查 `/health/ready`，并顺带刷新版本与进程指标（metrics 404 忽略为 null）。 */
export async function checkEngineHealth(options: { silent?: boolean } = {}): Promise<void> {
  if (healthPromise) return healthPromise
  healthPromise = refreshSnapshot(options.silent === true)
    .catch(() => {
      engineOnline.value = false
    })
    .finally(() => {
      healthPromise = null
    })
  return healthPromise
}

async function runBootstrap(): Promise<AuthBootResult> {
  authReady.value = false
  bootError.value = null

  try {
    const status = await authApi.getInitialization({ skipAuthRedirect: true })
    initialized.value = status.initialized
  } catch (error) {
    engineOnline.value = false
    bootError.value = errorMessage(error, '无法连接到引擎，请确认服务正在运行')
    const stored = readStoredSession()
    if (stored && stored.expiresAt > Date.now()) {
      applySession(stored)
    } else {
      clearSessionInternal()
    }
    authReady.value = true
    return 'offline'
  }

  if (!initialized.value) {
    clearSessionInternal()
    authReady.value = true
    return 'setup'
  }

  const stored = readStoredSession()
  if (!stored || stored.expiresAt <= Date.now()) {
    clearSessionInternal()
    authReady.value = true
    return 'anonymous'
  }

  applySession(stored)
  try {
    const me = await usersApi.me({ skipAuthRedirect: true })
    user.value = me
    persistSession()
    await checkEngineHealth()
    authReady.value = true
    return 'authenticated'
  } catch (error) {
    if (error instanceof ApiError && (error.status === 401 || error.status === 403)) {
      clearSessionInternal()
      authReady.value = true
      return 'anonymous'
    }
    if (error instanceof ApiError && error.status === 0) {
      engineOnline.value = false
    } else {
      await checkEngineHealth()
    }
    authReady.value = true
    return 'offline'
  }
}

/** 首次启动：查初始化状态；已初始化时校验本地未过期 token 并拉取引擎快照。 */
export function bootstrapAuth(): Promise<AuthBootResult> {
  if (bootstrapPromise) return bootstrapPromise
  bootstrapPromise = runBootstrap()
    .catch((error: unknown) => {
      bootError.value = errorMessage(error, '无法连接到引擎，请确认服务正在运行')
      authReady.value = true
      return 'offline' as const
    })
    .finally(() => {
      bootstrapPromise = null
    })
  return bootstrapPromise
}

/** 路由守卫用：只启动一次 bootstrap；之后直接返回。 */
export async function ensureAuthReady(): Promise<void> {
  if (authReady.value) return
  await bootstrapAuth()
}

/** 首次设置：创建管理员后自动用同一组凭据登录并进入首页。 */
export async function setupAdmin(payload: InitializationRequest): Promise<User> {
  try {
    await authApi.initialize(payload)
  } catch (error) {
    if (error instanceof ApiError && (error.status === 409 || error.code === 'already_initialized')) {
      initialized.value = true
    }
    throw error
  }
  initialized.value = true
  return login({ username: payload.username, password: payload.password })
}

export async function login(payload: LoginRequest): Promise<User> {
  const result = await authApi.login(payload)
  sessionEpoch += 1
  token.value = result.access_token
  expiresAt.value = Date.now() + Math.max(0, result.expires_in) * 1000
  user.value = result.user
  initialized.value = true
  bootError.value = null
  persistSession()
  scheduleExpiry()
  void checkEngineHealth()
  return result.user
}

/** 退出登录：调用后端撤销该用户所有设备上的令牌；本地无论如何都会清空并回登录页。 */
export async function logout(): Promise<void> {
  if (logoutPromise) return logoutPromise
  logoutPromise = (async () => {
    const browserOffline = typeof navigator !== 'undefined' && navigator.onLine === false
    if (!browserOffline) {
      try {
        await authApi.logout({ skipAuthRedirect: true, timeoutMs: 5_000 })
      } catch {
        // 网络不可用时也清理本地会话。
      }
    }
    clearSessionInternal()
    navigateToLogin()
    // 初始化状态仍未知时不要清掉 bootError（否则守卫会误判为未初始化）；能连上就重新确认。
    if (bootError.value !== null) void reconcileAfterReconnect()
  })().finally(() => {
    logoutPromise = null
  })
  return logoutPromise
}

export function markEngineOffline(): void {
  engineOnline.value = false
}

configureApi({
  getToken: () => token.value,
  onUnauthorized: (_error, requestToken) => {
    // 只处理当前会话发出的 401；旧会话的迟到响应不能清掉新登录的会话。
    if (requestToken !== token.value) return
    handleUnauthorized()
  },
  onOffline: () => {
    engineOnline.value = false
  },
  onReachable: () => {
    if (!healthInFlight && engineOnline.value !== true) engineOnline.value = true
  },
})

export function useAuth() {
  return {
    token,
    expiresAt,
    user,
    initialized,
    authReady,
    engineOnline,
    systemInfo,
    systemMetrics,
    bootError,
    isAuthenticated,
    isSuperuser,
    userInitial,
    userRoleLabel,
    engineVersion,
    engineStatusLabel,
    residentMemoryMb,
    uptimeSeconds,
    bootstrapAuth,
    ensureAuthReady,
    setupAdmin,
    login,
    logout,
    checkEngineHealth,
    refreshSystemInfo,
    refreshSystemMetrics,
    markEngineOffline,
    handleUnauthorized,
  }
}
