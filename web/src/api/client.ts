/**
 * 决策 1A：轻量原生 fetch 封装。
 *
 * 约定：
 * - 所有请求走站内相对路径；除 `/health/*` 与已带 `/api/` 前缀的路径外，自动拼 `/api/v1`。
 * - 自动附带 `Authorization: Bearer <token>` 与 `credentials: 'same-origin'`。
 * - 网络异常只标记引擎离线（通过钩子交给 auth store），不弹 toast、不自动重试。
 * - 401 触发全局未认证回调（登录/首次设置页与显式 skipAuthRedirect 的请求除外）。
 * - 429 只透出 retryAfter，由页面做内联倒计时，绝不死循环重试。
 */

import type {
  ApiErrorDetail,
  DownloadCreateRequest,
  DownloadListQuery,
  DownloadListResult,
  DownloadSubmission,
  DownloadTaskRecord,
  DownloadUpdateRequest,
  DownloaderChoice,
  DownloaderCreateRequest,
  DownloaderOption,
  DownloaderPatchRequest,
  DownloaderRecord,
  DownloaderTestResult,
  FieldErrors,
  HealthResponse,
  InitializationRequest,
  InitializationStatus,
  LoginRequest,
  MediaInfo,
  MediaRecognizeParams,
  MediaRecognizePathParams,
  MediaSearchParams,
  MediaServerCreateRequest,
  MediaServerPatchRequest,
  MediaServerRecord,
  MediaServerTestResult,
  MediaType,
  MusicOrganizeRequest,
  MusicRelease,
  MusicScanRequest,
  MusicScanResult,
  MusicSearchResponse,
  MusicTag,
  MusicTagRequest,
  ModulePatchRequest,
  ModuleRunResponse,
  ModuleView,
  NotificationCreateRequest,
  NotificationPatchRequest,
  NotificationTestResult,
  NotificationView,
  OrganizeResult,
  Page,
  PageQuery,
  PlaybackThrottleCheck,
  PlaybackThrottlePatch,
  PlaybackThrottleStatus,
  PriorityProfileCreateRequest,
  PriorityProfilePatchRequest,
  PriorityProfileView,
  RecognizeContext,
  SearchContext,
  SearchLastContext,
  SearchLastParams,
  SearchMediaParams,
  SearchTitleParams,
  SeasonInfo,
  SiteCookieRequest,
  SiteCreateRequest,
  SiteOption,
  SitePatchRequest,
  SiteRecord,
  SiteTestResult,
  SubscriptionCheckResult,
  SubscriptionCreateRequest,
  SubscriptionListQuery,
  SubscriptionPatchRequest,
  SubscriptionRecord,
  SystemInfo,
  SystemMetricsResponse,
  SystemSetting,
  SystemSettingList,
  TokenResponse,
  TransferListQuery,
  TransferRecord,
  User,
  UserCreateRequest,
  UserPatchRequest,
  WatchDirectoryRecord,
  WatcherCreateRequest,
  WatcherPatchRequest,
  WatchScanResult,
  WebhookCreateRequest,
  WebhookDeliveryResult,
  WebhookPatchRequest,
  WebhookView,
  CreateMcpKeyRequest,
  CreatedMcpKeyResponse,
  McpApiKeyRecord,
  McpAuditRecord,
} from './types'

const DEFAULT_API_PREFIX = '/api/v1'
const DEFAULT_TIMEOUT_MS = 15_000

export type QueryValue = string | number | boolean | null | undefined

/** 系统设置写入值：界面只写字符串、布尔、数字或 null（敏感键留空时绝不调用）。 */
export type SystemSettingValue = string | boolean | number | null

/** `PUT /sites/priorities` 的单条更新。 */
export interface SitePriorityUpdate {
  id: number
  priority: number
}

/** `POST /sites/cookiecloud/sync` 的同步结果。 */
export interface CookieCloudSyncResult {
  message: string
  updated_sites: number
  domain_count: number
  skipped_expired: number
  skipped_blacklisted: number
  skipped_cloudflare: number
}

export interface ApiRequestOptions {
  method?: 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE'
  /** 请求体；普通对象/数组会自动 JSON 序列化。 */
  body?: unknown
  /** 查询参数；undefined、null 与空字符串不会出现在 URL 上。 */
  query?: Record<string, QueryValue>
  headers?: Record<string, string>
  signal?: AbortSignal
  /** 不附带 Authorization（登录、首次设置等公开接口）。 */
  skipAuth?: boolean
  /** 401 时不触发全局跳转（由调用方自行处理）。 */
  skipAuthRedirect?: boolean
  /** 超时毫秒，默认 15000；传 0 关闭。 */
  timeoutMs?: number
}

export interface ApiClientHooks {
  getToken?: () => string | null
  /** 401 回调；requestToken 是发起该请求时实际使用的 token，用于丢弃跨会话的过期响应。 */
  onUnauthorized?: (error: ApiError, requestToken: string | null) => void
  onOffline?: () => void
  onReachable?: () => void
}

const hooks: ApiClientHooks = {}

/** 由 auth store 安装 token/401/离线钩子；客户端不反向依赖 store。 */
export function configureApi(patch: ApiClientHooks): void {
  Object.assign(hooks, patch)
}

/** 服务端/网络错误的统一类型。`status === 0` 表示请求未到达服务器。 */
export class ApiError extends Error {
  readonly status: number
  readonly code: string
  readonly details: ApiErrorDetail[]
  readonly retryAfter: number | null

  constructor(
    status: number,
    code: string,
    message: string,
    details: ApiErrorDetail[] = [],
    retryAfter: number | null = null,
  ) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.code = code
    this.details = details
    this.retryAfter = retryAfter
    Object.setPrototypeOf(this, ApiError.prototype)
  }
}

export function isApiError(error: unknown): error is ApiError {
  return error instanceof ApiError
}

export function isAbortError(error: unknown): boolean {
  return error instanceof ApiError && error.code === 'aborted'
}

export function isUnauthorized(error: unknown): boolean {
  return error instanceof ApiError && error.status === 401
}

export function isForbidden(error: unknown): boolean {
  return error instanceof ApiError && error.status === 403
}

export function isNotFound(error: unknown): boolean {
  return error instanceof ApiError && error.status === 404
}

export function isValidationError(error: unknown): boolean {
  return error instanceof ApiError && error.status === 422
}

/** 502/503（以及 provider_unavailable）表示上游或数据源不可用，可附「重试」。 */
export function isProviderUnavailable(error: unknown): boolean {
  return (
    error instanceof ApiError &&
    (error.status === 502 || error.status === 503 || error.code === 'provider_unavailable')
  )
}

/** 只把中文可读消息交给界面；未知异常一律回退到调用方给的兜底文案。 */
export function errorMessage(error: unknown, fallback = '操作失败，请稍后重试'): string {
  if (error instanceof ApiError) {
    if (error.code === 'aborted') return fallback
    const text = error.message.trim()
    return text || fallback
  }
  return fallback
}

/**
 * 把 422 的 `details[].location` 精确映射为字段错误。
 * 例如 `['body', 'name']` → `{ name: '...' }`，`['body', 'rules', 'weights']` → `{ 'rules.weights': '...' }`。
 */
export function extractFieldErrors(error: unknown): FieldErrors {
  const result: FieldErrors = {}
  if (!(error instanceof ApiError) || error.details.length === 0) return result
  for (const detail of error.details) {
    const segments = [...detail.location]
    if (
      segments.length > 0 &&
      (segments[0] === 'body' || segments[0] === 'query' || segments[0] === 'path')
    ) {
      segments.shift()
    }
    const key = segments.length > 0 ? segments.join('.') : 'form'
    const text = detail.message.trim()
    if (text && !(key in result)) result[key] = text
  }
  return result
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isApiErrorDetail(value: unknown): value is ApiErrorDetail {
  if (!isRecord(value)) return false
  return (
    Array.isArray(value.location) &&
    value.location.every((part) => typeof part === 'string') &&
    typeof value.message === 'string' &&
    typeof value.error_type === 'string'
  )
}

interface ErrorPayload {
  code?: string
  message?: string
  details?: ApiErrorDetail[]
}

function readErrorPayload(text: string): ErrorPayload {
  if (!text.trim()) return {}
  try {
    const parsed: unknown = JSON.parse(text)
    if (!isRecord(parsed)) return {}
    const payload: ErrorPayload = {}
    if (typeof parsed.code === 'string' && parsed.code) payload.code = parsed.code
    if (typeof parsed.message === 'string' && parsed.message) payload.message = parsed.message
    if (Array.isArray(parsed.details)) {
      payload.details = parsed.details.filter(isApiErrorDetail)
    }
    return payload
  } catch {
    return {}
  }
}

function defaultCodeForStatus(status: number): string {
  switch (status) {
    case 400:
      return 'bad_request'
    case 401:
      return 'unauthorized'
    case 403:
      return 'forbidden'
    case 404:
      return 'not_found'
    case 405:
      return 'method_not_allowed'
    case 409:
      return 'conflict'
    case 422:
      return 'validation_error'
    case 429:
      return 'rate_limited'
    case 502:
      return 'bad_gateway'
    case 503:
      return 'service_unavailable'
    default:
      return 'http_error'
  }
}

function statusMessage(status: number): string {
  if (status === 400) return '请求不正确，请检查后重试'
  if (status === 401) return '登录已过期，请重新登录'
  if (status === 403) return '没有权限执行这个操作'
  if (status === 404) return '请求的内容不存在'
  if (status === 405) return '这个操作暂时不可用'
  if (status === 409) return '操作冲突，请稍后重试'
  if (status === 422) return '填写的内容有误，请检查后重试'
  if (status === 429) return '操作太频繁，请稍后再试'
  if (status >= 500) return '服务暂时不可用，请稍后重试'
  return '请求失败，请稍后重试'
}

function parseRetryAfter(value: string | null): number | null {
  if (!value) return null
  const trimmed = value.trim()
  if (!trimmed) return null
  if (/^\d+$/.test(trimmed)) {
    const seconds = Number.parseInt(trimmed, 10)
    return Number.isFinite(seconds) ? Math.max(0, seconds) : null
  }
  const timestamp = Date.parse(trimmed)
  if (Number.isNaN(timestamp)) return null
  return Math.max(0, Math.ceil((timestamp - Date.now()) / 1000))
}

function isAuthPage(): boolean {
  if (typeof window === 'undefined') return false
  const path = window.location.pathname.replace(/\/+$/, '') || '/'
  return path.endsWith('/login') || path.endsWith('/setup')
}

/** 读取服务端注入的 API 前缀 meta；非法值回退到 `/api/v1`（兼容 Vite 开发模式）。 */
export function getApiPrefix(): string {
  if (typeof document === 'undefined') return DEFAULT_API_PREFIX
  const raw = document
    .querySelector('meta[name="omni-api-prefix"]')
    ?.getAttribute('content')
  if (!raw) return DEFAULT_API_PREFIX
  if (!raw.startsWith('/') || raw.startsWith('//')) return DEFAULT_API_PREFIX
  if (/[\u0000-\u001f\u007f\s\\?#]/.test(raw)) return DEFAULT_API_PREFIX
  const normalized = raw.replace(/\/+$/, '')
  return normalized.length > 0 ? normalized : DEFAULT_API_PREFIX
}

/** 把相对路径规范为站内 API 地址；拒绝绝对 URL 与协议相对 URL。 */
export function resolveApiPath(path: string): string {
  const trimmed = path.trim()
  if (!trimmed) throw new ApiError(0, 'invalid_path', '请求地址不能为空')
  if (/^[a-z][a-z0-9+.-]*:/i.test(trimmed) || trimmed.startsWith('//')) {
    throw new ApiError(0, 'invalid_path', '请求地址必须使用站内相对路径')
  }
  const withSlash = trimmed.startsWith('/') ? trimmed : `/${trimmed}`
  if (withSlash === '/health' || withSlash.startsWith('/health/')) {
    return withSlash
  }
  return `${getApiPrefix()}${withSlash}`
}

/** 拼接查询串；undefined、null、空字符串一律省略（后端 deny_unknown_fields 且空值易 422）。 */
export function buildQueryString(query: Record<string, QueryValue> | undefined): string {
  if (!query) return ''
  const params = new URLSearchParams()
  for (const [key, value] of Object.entries(query)) {
    if (value === undefined || value === null) continue
    const text = String(value)
    if (text === '') continue
    params.append(key, text)
  }
  const serialized = params.toString()
  return serialized ? `?${serialized}` : ''
}

function notifyOffline(): void {
  try {
    hooks.onOffline?.()
  } catch {
    // 钩子异常不影响原始错误上抛。
  }
}

function notifyReachable(): void {
  try {
    hooks.onReachable?.()
  } catch {
    // 钩子异常不影响正常响应。
  }
}

function notifyUnauthorized(error: ApiError, requestToken: string | null): void {
  try {
    hooks.onUnauthorized?.(error, requestToken)
  } catch {
    // 钩子异常不覆盖 401 错误本身。
  }
}

async function requestRaw(path: string, options: ApiRequestOptions = {}): Promise<unknown> {
  const url = `${resolveApiPath(path)}${buildQueryString(options.query)}`
  const method = options.method ?? 'GET'
  const headers = new Headers(options.headers)
  headers.set('Accept', 'application/json')

  let body: BodyInit | undefined
  if (options.body !== undefined) {
    if (
      options.body instanceof FormData ||
      options.body instanceof Blob ||
      options.body instanceof URLSearchParams
    ) {
      body = options.body
    } else {
      if (!headers.has('Content-Type')) headers.set('Content-Type', 'application/json')
      body = JSON.stringify(options.body)
    }
  }

  let requestToken: string | null = null
  if (!options.skipAuth) {
    requestToken = hooks.getToken?.() ?? null
    if (requestToken && !headers.has('Authorization')) {
      headers.set('Authorization', `Bearer ${requestToken}`)
    }
  }

  const controller = new AbortController()
  let timedOut = false
  let timer: number | undefined
  const timeoutMs = options.timeoutMs ?? DEFAULT_TIMEOUT_MS
  if (timeoutMs > 0) {
    timer = window.setTimeout(() => {
      timedOut = true
      controller.abort()
    }, timeoutMs)
  }
  const callerSignal = options.signal
  const onCallerAbort = (): void => controller.abort()
  if (callerSignal) {
    if (callerSignal.aborted) controller.abort()
    else callerSignal.addEventListener('abort', onCallerAbort, { once: true })
  }

  const cleanup = (): void => {
    if (timer !== undefined) {
      window.clearTimeout(timer)
      timer = undefined
    }
    callerSignal?.removeEventListener('abort', onCallerAbort)
  }

  try {
    let response: Response
    try {
      response = await fetch(url, {
        method,
        headers,
        body,
        credentials: 'same-origin',
        cache: 'no-store',
        signal: controller.signal,
      })
    } catch {
      if (callerSignal?.aborted) throw new ApiError(0, 'aborted', '请求已取消')
      if (timedOut) {
        notifyOffline()
        throw new ApiError(0, 'timeout', '引擎响应超时，请稍后再试')
      }
      notifyOffline()
      throw new ApiError(0, 'network_error', '无法连接到引擎，请确认服务正在运行')
    }

    notifyReachable()

    let text: string
    try {
      text = response.status === 204 ? '' : await response.text()
    } catch {
      if (callerSignal?.aborted) throw new ApiError(0, 'aborted', '请求已取消')
      if (timedOut) {
        notifyOffline()
        throw new ApiError(0, 'timeout', '引擎响应超时，请稍后再试')
      }
      notifyOffline()
      throw new ApiError(0, 'network_error', '无法连接到引擎，请确认服务正在运行')
    }

    if (!response.ok) {
      const payload = readErrorPayload(text)
      const error = new ApiError(
        response.status,
        payload.code ?? defaultCodeForStatus(response.status),
        payload.message?.trim() || statusMessage(response.status),
        payload.details ?? [],
        parseRetryAfter(response.headers.get('Retry-After')),
      )
      if (
        response.status === 401 &&
        error.code !== 'mfa_required' &&
        !options.skipAuthRedirect &&
        !isAuthPage()
      ) {
        notifyUnauthorized(error, requestToken)
      }
      throw error
    }

    if (response.status === 204 || !text.trim()) return undefined
    try {
      return JSON.parse(text) as unknown
    } catch {
      throw new ApiError(
        response.status,
        'invalid_response',
        '引擎返回了无法识别的内容，请稍后再试',
      )
    }
  } finally {
    cleanup()
  }
}

/** 发起一次强类型 API 请求；204 返回 undefined。 */
export async function apiRequest<T>(
  path: string,
  options: ApiRequestOptions = {},
): Promise<T> {
  const data = await requestRaw(path, options)
  return data as T
}

let resourceCookieEpoch = 0
let resourceCookiePromise: Promise<void> | null = null
let resourceCookieController: AbortController | null = null
let resourceCookieToken: string | null = null

/** 登出、401 或切换令牌时中止并丢弃在途资源 Cookie 刷新，防止跨会话复用。 */
export function resetResourceCookieRefresh(): void {
  resourceCookieEpoch += 1
  if (resourceCookieController) {
    resourceCookieController.abort()
    resourceCookieController = null
  }
  resourceCookiePromise = null
  resourceCookieToken = null
}

/**
 * 调用 `GET /api/v1/users/me` 刷新 `omnipilot_resource` HttpOnly Cookie。
 * 流式搜索（EventSource）与 `/api/v1/music/cover` 只认这个 Cookie，发起前必须先调用。
 * 仅在同一会话令牌内合并并发请求；切换令牌或会话重置会立即中止旧请求。
 */
export function ensureResourceCookie(): Promise<void> {
  const token = hooks.getToken?.() ?? null
  if (resourceCookiePromise && resourceCookieToken === token) {
    return resourceCookiePromise
  }
  if (resourceCookiePromise) {
    resetResourceCookieRefresh()
  }
  const epoch = resourceCookieEpoch
  const controller = new AbortController()
  resourceCookieController = controller
  resourceCookieToken = token
  const pending = apiRequest<User>('/users/me', {
    method: 'GET',
    signal: controller.signal,
  })
    .then(() => {
      if (epoch !== resourceCookieEpoch) {
        throw new ApiError(0, 'aborted', '会话已变更，请重试')
      }
    })
    .finally(() => {
      if (epoch === resourceCookieEpoch) {
        resourceCookiePromise = null
        resourceCookieController = null
        resourceCookieToken = null
      }
    })
  resourceCookiePromise = pending
  return pending
}

export const authApi = {
  getInitialization(options: ApiRequestOptions = {}): Promise<InitializationStatus> {
    return apiRequest<InitializationStatus>('/auth/initialization', {
      ...options,
      method: 'GET',
      skipAuth: true,
      skipAuthRedirect: true,
    })
  },
  initialize(payload: InitializationRequest, options: ApiRequestOptions = {}): Promise<User> {
    return apiRequest<User>('/auth/initialization', {
      ...options,
      method: 'POST',
      body: payload,
      skipAuth: true,
      skipAuthRedirect: true,
    })
  },
  login(payload: LoginRequest, options: ApiRequestOptions = {}): Promise<TokenResponse> {
    return apiRequest<TokenResponse>('/auth/login', {
      ...options,
      method: 'POST',
      body: payload,
      skipAuth: true,
      skipAuthRedirect: true,
    })
  },
  logout(options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>('/auth/logout', {
      ...options,
      method: 'POST',
      skipAuthRedirect: true,
    })
  },
}

export const systemApi = {
  info(options: ApiRequestOptions = {}): Promise<SystemInfo> {
    return apiRequest<SystemInfo>('/system/info', {
      ...options,
      method: 'GET',
      skipAuth: true,
      skipAuthRedirect: true,
    })
  },
  metrics(options: ApiRequestOptions = {}): Promise<SystemMetricsResponse> {
    return apiRequest<SystemMetricsResponse>('/system/metrics', { ...options, method: 'GET' })
  },
  ready(options: ApiRequestOptions = {}): Promise<HealthResponse> {
    return apiRequest<HealthResponse>('/health/ready', {
      timeoutMs: 5_000,
      ...options,
      method: 'GET',
      skipAuth: true,
      skipAuthRedirect: true,
    })
  },
  live(options: ApiRequestOptions = {}): Promise<HealthResponse> {
    return apiRequest<HealthResponse>('/health/live', {
      timeoutMs: 5_000,
      ...options,
      method: 'GET',
      skipAuth: true,
      skipAuthRedirect: true,
    })
  },
  listSettings(options: ApiRequestOptions = {}): Promise<SystemSettingList> {
    return apiRequest<SystemSettingList>('/system/settings', {
      ...options,
      method: 'GET',
    })
  },
  getSetting(key: string, options: ApiRequestOptions = {}): Promise<SystemSetting> {
    return apiRequest<SystemSetting>(`/system/settings/${encodeURIComponent(key)}`, {
      ...options,
      method: 'GET',
    })
  },
  putSetting(
    key: string,
    value: SystemSettingValue,
    options: ApiRequestOptions = {},
  ): Promise<void> {
    return apiRequest<void>(`/system/settings/${encodeURIComponent(key)}`, {
      ...options,
      method: 'PUT',
      body: value,
    })
  },
  deleteSetting(key: string, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/system/settings/${encodeURIComponent(key)}`, {
      ...options,
      method: 'DELETE',
    })
  },
}

const THROTTLE_PATH = '/system/playback-throttle'

/** 保存和恢复会当场联系每台下载器，连不上时要等它超时。 */
const THROTTLE_TIMEOUT_MS = 60_000

export const playbackThrottleApi = {
  status(options: ApiRequestOptions = {}): Promise<PlaybackThrottleStatus> {
    return apiRequest<PlaybackThrottleStatus>(THROTTLE_PATH, { ...options, method: 'GET' })
  },
  update(
    patch: PlaybackThrottlePatch,
    options: ApiRequestOptions = {},
  ): Promise<PlaybackThrottleStatus> {
    return apiRequest<PlaybackThrottleStatus>(THROTTLE_PATH, {
      timeoutMs: THROTTLE_TIMEOUT_MS,
      ...options,
      method: 'PATCH',
      body: patch,
    })
  },
  check(options: ApiRequestOptions = {}): Promise<{ downloaders: PlaybackThrottleCheck[] }> {
    return apiRequest<{ downloaders: PlaybackThrottleCheck[] }>(`${THROTTLE_PATH}/preflight`, {
      timeoutMs: THROTTLE_TIMEOUT_MS,
      ...options,
      method: 'POST',
    })
  },
  restore(options: ApiRequestOptions = {}): Promise<PlaybackThrottleStatus> {
    return apiRequest<PlaybackThrottleStatus>(`${THROTTLE_PATH}/restore`, {
      timeoutMs: THROTTLE_TIMEOUT_MS,
      ...options,
      method: 'POST',
    })
  },
}

export const usersApi = {
  me(options: ApiRequestOptions = {}): Promise<User> {
    return apiRequest<User>('/users/me', { ...options, method: 'GET' })
  },
  list(query: PageQuery = {}, options: ApiRequestOptions = {}): Promise<Page<User>> {
    return apiRequest<Page<User>>('/users', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
  get(id: number, options: ApiRequestOptions = {}): Promise<User> {
    return apiRequest<User>(`/users/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'GET',
    })
  },
  create(payload: UserCreateRequest, options: ApiRequestOptions = {}): Promise<User> {
    return apiRequest<User>('/users', { ...options, method: 'POST', body: payload })
  },
  update(id: number, payload: UserPatchRequest, options: ApiRequestOptions = {}): Promise<User> {
    return apiRequest<User>(`/users/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'PATCH',
      body: payload,
    })
  },
  remove(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/users/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'DELETE',
    })
  },
}

export const mediaApi = {
  detail(
    source: string,
    id: string,
    mediaType: MediaType | null = null,
    options: ApiRequestOptions = {},
  ): Promise<MediaInfo> {
    const query: Record<string, QueryValue> = {}
    if (mediaType && mediaType !== 'unknown') query.media_type = mediaType
    return apiRequest<MediaInfo>(
      `/media/${encodeURIComponent(source)}/${encodeURIComponent(id)}`,
      { ...options, method: 'GET', query },
    )
  },
  recognize(params: MediaRecognizeParams, options: ApiRequestOptions = {}): Promise<RecognizeContext> {
    return apiRequest<RecognizeContext>('/media/recognize', {
      ...options,
      method: 'GET',
      query: {
        title: params.title,
        subtitle: params.subtitle,
        custom_words: params.custom_words,
        sources: params.sources,
      },
    })
  },
  recognizePath(
    params: MediaRecognizePathParams,
    options: ApiRequestOptions = {},
  ): Promise<RecognizeContext> {
    return apiRequest<RecognizeContext>('/media/recognize-path', {
      ...options,
      method: 'GET',
      query: { path: params.path, custom_words: params.custom_words, sources: params.sources },
    })
  },
  search(params: MediaSearchParams, options: ApiRequestOptions = {}): Promise<Page<MediaInfo>> {
    return apiRequest<Page<MediaInfo>>('/media/search', {
      ...options,
      method: 'GET',
      query: {
        title: params.title,
        media_type: params.media_type,
        page: params.page,
        page_size: params.page_size,
        sources: params.sources,
      },
    })
  },
  seasons(tmdbId: string | number, query: PageQuery = {}, options: ApiRequestOptions = {}): Promise<Page<SeasonInfo>> {
    return apiRequest<Page<SeasonInfo>>(
      `/media/tmdb/${encodeURIComponent(String(tmdbId))}/seasons`,
      { ...options, method: 'GET', query: { page: query.page, page_size: query.page_size } },
    )
  },
  season(
    tmdbId: string | number,
    season: number,
    options: ApiRequestOptions = {},
  ): Promise<SeasonInfo> {
    return apiRequest<SeasonInfo>(
      `/media/tmdb/${encodeURIComponent(String(tmdbId))}/seasons/${encodeURIComponent(String(season))}`,
      { ...options, method: 'GET' },
    )
  },
  /** 与 `seasons` 同义；第 4 步起统一使用这个命名。 */
  tmdbSeasons(
    tmdbId: string | number,
    query: PageQuery = {},
    options: ApiRequestOptions = {},
  ): Promise<Page<SeasonInfo>> {
    return this.seasons(tmdbId, query, options)
  },
  /** 与 `season` 同义；返回该季全部分集。 */
  tmdbSeasonDetail(
    tmdbId: string | number,
    season: number,
    options: ApiRequestOptions = {},
  ): Promise<SeasonInfo> {
    return this.season(tmdbId, season, options)
  },
}

export interface MusicSearchParams {
  q: string
  kind?: string
  limit?: number
}

export const musicApi = {
  /** 音乐封面只认资源 Cookie，使用前先 `await ensureResourceCookie()`。 */
  coverUrl(path: string): string {
    return `${getApiPrefix()}/music/cover?path=${encodeURIComponent(path)}`
  },
  /** `POST /music/scan`（管理员）：扫描一个目录里的音频文件，单次最多 2000 个。 */
  scan(payload: MusicScanRequest, options: ApiRequestOptions = {}): Promise<MusicScanResult> {
    return apiRequest<MusicScanResult>('/music/scan', {
      timeoutMs: 120_000,
      ...options,
      method: 'POST',
      body: payload,
    })
  },
  /** `GET /music/search`：在 MusicBrainz 搜发行版或录音。 */
  search(
    params: MusicSearchParams,
    options: ApiRequestOptions = {},
  ): Promise<MusicSearchResponse> {
    return apiRequest<MusicSearchResponse>('/music/search', {
      timeoutMs: 30_000,
      ...options,
      method: 'GET',
      query: { q: params.q, kind: params.kind, limit: params.limit },
    })
  },
  /** `GET /music/releases/{mbid}`：发行版详情（曲目、地区、厂牌）。 */
  release(mbid: string, options: ApiRequestOptions = {}): Promise<MusicRelease> {
    return apiRequest<MusicRelease>(`/music/releases/${encodeURIComponent(mbid)}`, {
      timeoutMs: 30_000,
      ...options,
      method: 'GET',
    })
  },
  /** `POST /music/tag`（管理员）：写回一个文件的标签；未改字段不要传。 */
  tag(payload: MusicTagRequest, options: ApiRequestOptions = {}): Promise<MusicTag> {
    return apiRequest<MusicTag>('/music/tag', {
      timeoutMs: 30_000,
      ...options,
      method: 'POST',
      body: payload,
    })
  },
  /** `POST /music/organize`（管理员）：整理一个音频文件。 */
  organize(
    payload: MusicOrganizeRequest,
    options: ApiRequestOptions = {},
  ): Promise<OrganizeResult> {
    return apiRequest<OrganizeResult>('/music/organize', {
      ...options,
      method: 'POST',
      body: payload,
    })
  },
}

function encodeSites(sites: number[] | string | undefined): string | undefined {
  if (Array.isArray(sites)) return sites.length > 0 ? sites.join(',') : undefined
  return sites
}

function searchQuery(params: SearchTitleParams | SearchMediaParams): Record<string, QueryValue> {
  return {
    keyword: 'keyword' in params ? params.keyword : undefined,
    media_type: params.media_type,
    area: 'area' in params ? params.area : undefined,
    season: 'season' in params ? params.season : undefined,
    page: params.page,
    page_size: params.page_size,
    source_page: params.source_page,
    sites: encodeSites(params.sites),
    include_candidates: params.include_candidates,
    profile_id: params.profile_id,
    resolution: params.resolution,
    exclude_resolution: params.exclude_resolution,
    source: params.source,
    exclude_source: params.exclude_source,
    hdr: params.hdr,
    exclude_hdr: params.exclude_hdr,
    free_only: params.free_only,
    exclude_hr: params.exclude_hr,
    min_seeders: params.min_seeders,
    min_size_gb: params.min_size_gb,
    max_size_gb: params.max_size_gb,
    include: params.include,
    exclude: params.exclude,
    sort_by: params.sort_by,
    sort_order: params.sort_order,
  }
}

/** 资源搜索：`GET /search/title` 与 `GET /search/media/{source}/{id}`，均返回评分后的分页结果。 */
export const searchApi = {
  title(params: SearchTitleParams, options: ApiRequestOptions = {}): Promise<Page<SearchContext>> {
    return apiRequest<Page<SearchContext>>('/search/title', {
      timeoutMs: 130_000,
      ...options,
      method: 'GET',
      query: searchQuery(params),
    })
  },
  media(
    source: string,
    id: string,
    params: SearchMediaParams = {},
    options: ApiRequestOptions = {},
  ): Promise<Page<SearchContext>> {
    return apiRequest<Page<SearchContext>>(
      `/search/media/${encodeURIComponent(source)}/${encodeURIComponent(id)}`,
      { timeoutMs: 130_000, ...options, method: 'GET', query: searchQuery(params) },
    )
  },
  /**
   * `GET /search/last`：不重搜站点，在最近一次结果缓存上按方案、临时筛选与排序重算。
   * 查询串由 `buildQueryString` 用 `URLSearchParams` 编码（`hdr10+` → `hdr10%2B`），空值自动省略。
   */
  last(params: SearchLastParams = {}, options: ApiRequestOptions = {}): Promise<Page<SearchContext>> {
    return apiRequest<Page<SearchContext>>('/search/last', {
      ...options,
      method: 'GET',
      query: {
        page: params.page,
        page_size: params.page_size,
        profile_id: params.profile_id,
        resolution: params.resolution,
        exclude_resolution: params.exclude_resolution,
        source: params.source,
        exclude_source: params.exclude_source,
        hdr: params.hdr,
        exclude_hdr: params.exclude_hdr,
        free_only: params.free_only,
        exclude_hr: params.exclude_hr,
        min_seeders: params.min_seeders,
        min_size_gb: params.min_size_gb,
        max_size_gb: params.max_size_gb,
        include: params.include,
        exclude: params.exclude,
        sites: params.sites,
        sort_by: params.sort_by,
        sort_order: params.sort_order,
      },
    })
  },
  lastContext(options: ApiRequestOptions = {}): Promise<SearchLastContext> {
    return apiRequest<SearchLastContext>('/search/last/context', { ...options, method: 'GET' })
  },
}

export const subscriptionsApi = {
  list(
    query: SubscriptionListQuery = {},
    options: ApiRequestOptions = {},
  ): Promise<Page<SubscriptionRecord>> {
    return apiRequest<Page<SubscriptionRecord>>('/subscriptions', {
      ...options,
      method: 'GET',
      query: {
        page: query.page,
        page_size: query.page_size,
        status: query.status,
        media_type: query.media_type,
      },
    })
  },
  get(id: number, options: ApiRequestOptions = {}): Promise<SubscriptionRecord> {
    return apiRequest<SubscriptionRecord>(`/subscriptions/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'GET',
    })
  },
  create(
    payload: SubscriptionCreateRequest,
    options: ApiRequestOptions = {},
  ): Promise<SubscriptionRecord> {
    return apiRequest<SubscriptionRecord>('/subscriptions', {
      ...options,
      method: 'POST',
      body: payload,
    })
  },
  update(
    id: number,
    payload: SubscriptionPatchRequest,
    options: ApiRequestOptions = {},
  ): Promise<SubscriptionRecord> {
    return apiRequest<SubscriptionRecord>(`/subscriptions/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'PATCH',
      body: payload,
    })
  },
  remove(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/subscriptions/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'DELETE',
    })
  },
  pause(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/subscriptions/${encodeURIComponent(String(id))}/pause`, {
      ...options,
      method: 'POST',
    })
  },
  resume(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/subscriptions/${encodeURIComponent(String(id))}/resume`, {
      ...options,
      method: 'POST',
    })
  },
  check(id: number, options: ApiRequestOptions = {}): Promise<SubscriptionCheckResult> {
    return apiRequest<SubscriptionCheckResult>(
      `/subscriptions/${encodeURIComponent(String(id))}/check`,
      { timeoutMs: 150_000, ...options, method: 'POST' },
    )
  },
}

export const downloadsApi = {
  list(query: DownloadListQuery = {}, options: ApiRequestOptions = {}): Promise<DownloadListResult> {
    return apiRequest<DownloadListResult>('/downloads', {
      ...options,
      method: 'GET',
      query: {
        downloader_id: query.downloader_id,
        status: query.status,
        page: query.page,
        page_size: query.page_size,
      },
    })
  },
  create(
    payload: DownloadCreateRequest,
    options: ApiRequestOptions = {},
  ): Promise<DownloadSubmission> {
    return apiRequest<DownloadSubmission>('/downloads', {
      ...options,
      method: 'POST',
      body: payload,
    })
  },
  update(
    downloaderId: number,
    infoHash: string,
    payload: DownloadUpdateRequest,
    options: ApiRequestOptions = {},
  ): Promise<DownloadTaskRecord> {
    return apiRequest<DownloadTaskRecord>(
      `/downloads/${encodeURIComponent(String(downloaderId))}/${encodeURIComponent(infoHash)}`,
      { ...options, method: 'PATCH', body: payload },
    )
  },
  remove(
    downloaderId: number,
    infoHash: string,
    deleteFiles = false,
    options: ApiRequestOptions = {},
  ): Promise<void> {
    return apiRequest<void>(
      `/downloads/${encodeURIComponent(String(downloaderId))}/${encodeURIComponent(infoHash)}`,
      { ...options, method: 'DELETE', query: { delete_files: deleteFiles || undefined } },
    )
  },
  pause(downloaderId: number, infoHash: string, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(
      `/downloads/${encodeURIComponent(String(downloaderId))}/${encodeURIComponent(infoHash)}/pause`,
      { ...options, method: 'POST' },
    )
  },
  resume(downloaderId: number, infoHash: string, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(
      `/downloads/${encodeURIComponent(String(downloaderId))}/${encodeURIComponent(infoHash)}/resume`,
      { ...options, method: 'POST' },
    )
  },
}

export const transfersApi = {
  list(
    query: TransferListQuery = {},
    options: ApiRequestOptions = {},
  ): Promise<Page<TransferRecord>> {
    return apiRequest<Page<TransferRecord>>('/transfers', {
      ...options,
      method: 'GET',
      query: { status: query.status, page: query.page, page_size: query.page_size },
    })
  },
  rollback(id: number, options: ApiRequestOptions = {}): Promise<TransferRecord> {
    return apiRequest<TransferRecord>(`/transfers/${encodeURIComponent(String(id))}/rollback`, {
      ...options,
      method: 'POST',
    })
  },
}

export const priorityProfilesApi = {
  list(query: PageQuery = {}, options: ApiRequestOptions = {}): Promise<Page<PriorityProfileView>> {
    return apiRequest<Page<PriorityProfileView>>('/priority-profiles', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
  get(id: number, options: ApiRequestOptions = {}): Promise<PriorityProfileView> {
    return apiRequest<PriorityProfileView>(
      `/priority-profiles/${encodeURIComponent(String(id))}`,
      { ...options, method: 'GET' },
    )
  },
  create(
    payload: PriorityProfileCreateRequest,
    options: ApiRequestOptions = {},
  ): Promise<PriorityProfileView> {
    return apiRequest<PriorityProfileView>('/priority-profiles', {
      ...options,
      method: 'POST',
      body: payload,
    })
  },
  update(
    id: number,
    payload: PriorityProfilePatchRequest,
    options: ApiRequestOptions = {},
  ): Promise<PriorityProfileView> {
    return apiRequest<PriorityProfileView>(
      `/priority-profiles/${encodeURIComponent(String(id))}`,
      { ...options, method: 'PATCH', body: payload },
    )
  },
  remove(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/priority-profiles/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'DELETE',
    })
  },
}

export const sitesApi = {
  /** 管理员得到完整脱敏记录，普通成员只得到启用站点选项；两者都满足 SiteOption。 */
  list(query: PageQuery = {}, options: ApiRequestOptions = {}): Promise<Page<SiteOption>> {
    return apiRequest<Page<SiteOption>>('/sites', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
  /** `GET /sites`（管理员）：完整脱敏记录，仅供控制中心管理分区调用。 */
  listAdmin(query: PageQuery = {}, options: ApiRequestOptions = {}): Promise<Page<SiteRecord>> {
    return apiRequest<Page<SiteRecord>>('/sites', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
  get(id: number, options: ApiRequestOptions = {}): Promise<SiteRecord> {
    return apiRequest<SiteRecord>(`/sites/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'GET',
    })
  },
  create(payload: SiteCreateRequest, options: ApiRequestOptions = {}): Promise<SiteRecord> {
    return apiRequest<SiteRecord>('/sites', { ...options, method: 'POST', body: payload })
  },
  update(id: number, payload: SitePatchRequest, options: ApiRequestOptions = {}): Promise<SiteRecord> {
    return apiRequest<SiteRecord>(`/sites/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'PATCH',
      body: payload,
    })
  },
  remove(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/sites/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'DELETE',
    })
  },
  /** `PUT /sites/{id}/cookie`：cookie 必填；ua 可省略。 */
  setCookie(
    id: number,
    payload: SiteCookieRequest,
    options: ApiRequestOptions = {},
  ): Promise<void> {
    return apiRequest<void>(`/sites/${encodeURIComponent(String(id))}/cookie`, {
      ...options,
      method: 'PUT',
      body: payload,
    })
  },
  /** `POST /sites/{id}/test`：测试站点连接，返回状态码、耗时与摘要。 */
  test(id: number, options: ApiRequestOptions = {}): Promise<SiteTestResult> {
    return apiRequest<SiteTestResult>(
      `/sites/${encodeURIComponent(String(id))}/test`,
      { timeoutMs: 30_000, ...options, method: 'POST' },
    )
  },
  /** `PUT /sites/priorities`：批量调整优先级，返回 204。 */
  updatePriorities(
    updates: SitePriorityUpdate[],
    options: ApiRequestOptions = {},
  ): Promise<void> {
    return apiRequest<void>('/sites/priorities', {
      ...options,
      method: 'PUT',
      body: updates,
    })
  },
  /** `POST /sites/cookiecloud/sync`：从 CookieCloud 同步 Cookie。 */
  cookiecloudSync(options: ApiRequestOptions = {}): Promise<CookieCloudSyncResult> {
    return apiRequest<CookieCloudSyncResult>('/sites/cookiecloud/sync', {
      timeoutMs: 60_000,
      ...options,
      method: 'POST',
    })
  },
}

export const watchersApi = {
  list(query: PageQuery = {}, options: ApiRequestOptions = {}): Promise<Page<WatchDirectoryRecord>> {
    return apiRequest<Page<WatchDirectoryRecord>>('/watchers', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
  get(id: number, options: ApiRequestOptions = {}): Promise<WatchDirectoryRecord> {
    return apiRequest<WatchDirectoryRecord>(`/watchers/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'GET',
    })
  },
  create(
    payload: WatcherCreateRequest,
    options: ApiRequestOptions = {},
  ): Promise<WatchDirectoryRecord> {
    return apiRequest<WatchDirectoryRecord>('/watchers', {
      ...options,
      method: 'POST',
      body: payload,
    })
  },
  update(
    id: number,
    payload: WatcherPatchRequest,
    options: ApiRequestOptions = {},
  ): Promise<WatchDirectoryRecord> {
    return apiRequest<WatchDirectoryRecord>(`/watchers/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'PATCH',
      body: payload,
    })
  },
  remove(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/watchers/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'DELETE',
    })
  },
  scan(id: number, options: ApiRequestOptions = {}): Promise<WatchScanResult> {
    return apiRequest<WatchScanResult>(
      `/watchers/${encodeURIComponent(String(id))}/scan`,
      { ...options, method: 'POST' },
    )
  },
}

export const downloadersApi = {
  /** 管理员得到完整记录，普通成员只得到已启用选项；两者都满足 DownloaderChoice。 */
  list(query: PageQuery = {}, options: ApiRequestOptions = {}): Promise<Page<DownloaderChoice>> {
    return apiRequest<Page<DownloaderChoice>>('/downloaders', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
  /** `GET /downloaders`（管理员）：完整脱敏记录，仅供控制中心管理分区调用。 */
  listAdmin(
    query: PageQuery = {},
    options: ApiRequestOptions = {},
  ): Promise<Page<DownloaderRecord>> {
    return apiRequest<Page<DownloaderRecord>>('/downloaders', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
  get(id: number, options: ApiRequestOptions = {}): Promise<DownloaderRecord> {
    return apiRequest<DownloaderRecord>(`/downloaders/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'GET',
    })
  },
  create(
    payload: DownloaderCreateRequest,
    options: ApiRequestOptions = {},
  ): Promise<DownloaderRecord> {
    return apiRequest<DownloaderRecord>('/downloaders', {
      ...options,
      method: 'POST',
      body: payload,
    })
  },
  update(
    id: number,
    payload: DownloaderPatchRequest,
    options: ApiRequestOptions = {},
  ): Promise<DownloaderRecord> {
    return apiRequest<DownloaderRecord>(`/downloaders/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'PATCH',
      body: payload,
    })
  },
  remove(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/downloaders/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'DELETE',
    })
  },
  test(id: number, options: ApiRequestOptions = {}): Promise<DownloaderTestResult> {
    return apiRequest<DownloaderTestResult>(
      `/downloaders/${encodeURIComponent(String(id))}/test`,
      { ...options, method: 'POST' },
    )
  },
}

export type { DownloaderOption }

export const mcpApi = {
  /** `GET /mcp/keys`：注意该接口直接返回数组，不分页；普通成员只得到自己的密钥。 */
  listKeys(options: ApiRequestOptions = {}): Promise<McpApiKeyRecord[]> {
    return apiRequest<McpApiKeyRecord[]>('/mcp/keys', { ...options, method: 'GET' })
  },
  /** `POST /mcp/keys`：明文 `raw_key` 只在这里返回一次，绝不落盘。 */
  createKey(
    payload: CreateMcpKeyRequest,
    options: ApiRequestOptions = {},
  ): Promise<CreatedMcpKeyResponse> {
    return apiRequest<CreatedMcpKeyResponse>('/mcp/keys', {
      ...options,
      method: 'POST',
      body: payload,
    })
  },
  revokeKey(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/mcp/keys/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'DELETE',
    })
  },
  /** `GET /mcp/audit`：调用记录分页；普通成员只看到自己的记录。 */
  audit(query: PageQuery = {}, options: ApiRequestOptions = {}): Promise<Page<McpAuditRecord>> {
    return apiRequest<Page<McpAuditRecord>>('/mcp/audit', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
}

export const modulesApi = {
  /** `GET /modules`（管理员）：5 个内置自动化模块。 */
  list(query: PageQuery = {}, options: ApiRequestOptions = {}): Promise<Page<ModuleView>> {
    return apiRequest<Page<ModuleView>>('/modules', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
  /** `PATCH /modules/{id}`：开关、运行间隔、配置。 */
  update(
    id: string,
    payload: ModulePatchRequest,
    options: ApiRequestOptions = {},
  ): Promise<ModuleView> {
    return apiRequest<ModuleView>(`/modules/${encodeURIComponent(id)}`, {
      ...options,
      method: 'PATCH',
      body: payload,
    })
  },
  /** `POST /modules/{id}/run`：立即运行一次；正在运行时返回 409 `module_busy`。 */
  run(id: string, options: ApiRequestOptions = {}): Promise<ModuleRunResponse> {
    return apiRequest<ModuleRunResponse>(`/modules/${encodeURIComponent(id)}/run`, {
      timeoutMs: 120_000,
      ...options,
      method: 'POST',
    })
  },
}

export const notificationsApi = {
  /** `GET /notifications`（管理员）：通知渠道分页。 */
  list(query: PageQuery = {}, options: ApiRequestOptions = {}): Promise<Page<NotificationView>> {
    return apiRequest<Page<NotificationView>>('/notifications', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
  create(
    payload: NotificationCreateRequest,
    options: ApiRequestOptions = {},
  ): Promise<NotificationView> {
    return apiRequest<NotificationView>('/notifications', {
      ...options,
      method: 'POST',
      body: payload,
    })
  },
  update(
    id: number,
    payload: NotificationPatchRequest,
    options: ApiRequestOptions = {},
  ): Promise<NotificationView> {
    return apiRequest<NotificationView>(`/notifications/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'PATCH',
      body: payload,
    })
  },
  remove(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/notifications/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'DELETE',
    })
  },
  /** `POST /notifications/{id}/test`：发送失败也返回 200，要看 `ok`。 */
  test(id: number, options: ApiRequestOptions = {}): Promise<NotificationTestResult> {
    return apiRequest<NotificationTestResult>(
      `/notifications/${encodeURIComponent(String(id))}/test`,
      { timeoutMs: 30_000, ...options, method: 'POST' },
    )
  },
}

export const webhooksApi = {
  /** `GET /webhooks`（管理员）：Webhook 分页；`url` 已脱敏。 */
  list(query: PageQuery = {}, options: ApiRequestOptions = {}): Promise<Page<WebhookView>> {
    return apiRequest<Page<WebhookView>>('/webhooks', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
  create(
    payload: WebhookCreateRequest,
    options: ApiRequestOptions = {},
  ): Promise<WebhookView> {
    return apiRequest<WebhookView>('/webhooks', {
      ...options,
      method: 'POST',
      body: payload,
    })
  },
  update(
    id: number,
    payload: WebhookPatchRequest,
    options: ApiRequestOptions = {},
  ): Promise<WebhookView> {
    return apiRequest<WebhookView>(`/webhooks/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'PATCH',
      body: payload,
    })
  },
  remove(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/webhooks/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'DELETE',
    })
  },
  /** `POST /webhooks/{id}/test`：返回是否送达、尝试次数与最后状态码。 */
  test(id: number, options: ApiRequestOptions = {}): Promise<WebhookDeliveryResult> {
    return apiRequest<WebhookDeliveryResult>(
      `/webhooks/${encodeURIComponent(String(id))}/test`,
      { timeoutMs: 60_000, ...options, method: 'POST' },
    )
  },
}

export const mediaServersApi = {
  list(
    query: PageQuery = {},
    options: ApiRequestOptions = {},
  ): Promise<Page<MediaServerRecord>> {
    return apiRequest<Page<MediaServerRecord>>('/media-servers', {
      ...options,
      method: 'GET',
      query: { page: query.page, page_size: query.page_size },
    })
  },
  create(
    payload: MediaServerCreateRequest,
    options: ApiRequestOptions = {},
  ): Promise<MediaServerRecord> {
    return apiRequest<MediaServerRecord>('/media-servers', {
      ...options,
      method: 'POST',
      body: payload,
    })
  },
  update(
    id: number,
    payload: MediaServerPatchRequest,
    options: ApiRequestOptions = {},
  ): Promise<MediaServerRecord> {
    return apiRequest<MediaServerRecord>(`/media-servers/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'PATCH',
      body: payload,
    })
  },
  remove(id: number, options: ApiRequestOptions = {}): Promise<void> {
    return apiRequest<void>(`/media-servers/${encodeURIComponent(String(id))}`, {
      ...options,
      method: 'DELETE',
    })
  },
  /** `POST /media-servers/{id}/test`：测试连接，返回名称、版本与耗时。 */
  test(id: number, options: ApiRequestOptions = {}): Promise<MediaServerTestResult> {
    return apiRequest<MediaServerTestResult>(
      `/media-servers/${encodeURIComponent(String(id))}/test`,
      { timeoutMs: 30_000, ...options, method: 'POST' },
    )
  },
}
