/**
 * 可见性感知轮询器（接口对照 §1.6）。
 *
 * - `document.hidden` 时暂停，不安排下一次定时器；
 * - 切回前台立刻拉一次（若上次仍在飞，则等它结束后补一次）；
 * - 严格单飞：上一次任务未结束前绝不发下一次；
 * - 间隔可传函数，每次排期时重新求值，实现动态间隔；
 * - `stop()` 会中止当前任务的 AbortSignal 并移除所有监听；
 * - `usePoller()` 在组件作用域销毁时自动 `stop()`，避免残留定时器与监听器。
 */

import { getCurrentInstance, onMounted, onScopeDispose } from 'vue'

export type PollInterval = number | (() => number)

export interface PollerOptions {
  /** 轮询任务；可读取传入的 AbortSignal 以便在 stop 时中止请求。 */
  task: (signal: AbortSignal) => Promise<void> | void
  /** 间隔毫秒；传函数时每次排期重新求值。 */
  interval: PollInterval
  /** start 时是否立即执行一次，默认 true。 */
  immediate?: boolean
  /** 任务抛错时回调；AbortError 不会触发。未提供时静默忽略，避免未处理拒绝。 */
  onError?: (error: unknown) => void
}

export interface Poller {
  readonly running: boolean
  readonly busy: boolean
  start(): void
  stop(): void
  /** 立即执行一次（仍受可见性与单飞约束；若在飞则返回当前任务的 Promise）。 */
  trigger(): Promise<void>
  /** 动态替换间隔；运行中会按新间隔重排下一次定时器。 */
  setInterval(interval: PollInterval): void
  /** 按当前间隔重新排期（例如函数间隔依赖的响应式状态刚变化）。 */
  reschedule(): void
}

function pageHidden(): boolean {
  return typeof document !== 'undefined' && document.hidden
}

export function createPoller(options: PollerOptions): Poller {
  let running = false
  let timer: number | undefined
  let intervalSource: PollInterval = options.interval
  let tokenSeq = 0
  let queuedRefresh = false
  let activeRun: {
    token: number
    promise: Promise<void>
    controller: AbortController
  } | null = null

  function resolveInterval(): number {
    const raw = typeof intervalSource === 'function' ? intervalSource() : intervalSource
    if (!Number.isFinite(raw) || raw < 0) return 0
    return raw
  }

  function clearTimer(): void {
    if (timer !== undefined) {
      window.clearTimeout(timer)
      timer = undefined
    }
  }

  function schedule(): void {
    clearTimer()
    if (!running || pageHidden()) return
    timer = window.setTimeout(() => {
      timer = undefined
      void tick()
    }, resolveInterval())
  }

  function tick(): Promise<void> {
    if (!running || pageHidden()) return Promise.resolve()
    if (activeRun) return activeRun.promise
    clearTimer()
    const token = ++tokenSeq
    const controller = new AbortController()
    const run = Promise.resolve()
      .then(() => options.task(controller.signal))
      .catch((error: unknown) => {
        if (controller.signal.aborted) return
        try {
          options.onError?.(error)
        } catch {
          // onError 自身异常不能让轮询器卡死在在飞状态。
        }
      })
      .then(() => {
        if (activeRun?.token !== token) return
        activeRun = null
        if (!running || pageHidden()) {
          queuedRefresh = false
          return
        }
        if (queuedRefresh) {
          queuedRefresh = false
          void tick()
          return
        }
        schedule()
      })
    activeRun = { token, promise: run, controller }
    return run
  }

  function onVisibilityChange(): void {
    if (!running) return
    if (pageHidden()) {
      clearTimer()
      queuedRefresh = false
      return
    }
    if (activeRun) {
      queuedRefresh = true
      return
    }
    clearTimer()
    void tick()
  }

  function start(): void {
    if (running) return
    running = true
    if (typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', onVisibilityChange)
    }
    if (pageHidden()) return
    if (options.immediate === false) schedule()
    else void tick()
  }

  function stop(): void {
    if (!running) return
    running = false
    clearTimer()
    tokenSeq += 1
    queuedRefresh = false
    const run = activeRun
    activeRun = null
    run?.controller.abort()
    if (typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', onVisibilityChange)
    }
  }

  function trigger(): Promise<void> {
    if (!running || pageHidden()) return Promise.resolve()
    if (activeRun) return activeRun.promise
    return tick()
  }

  function setIntervalSource(next: PollInterval): void {
    intervalSource = next
    if (running && !activeRun && !pageHidden()) schedule()
  }

  return {
    get running() {
      return running
    },
    get busy() {
      return activeRun !== null
    },
    start,
    stop,
    trigger,
    setInterval: setIntervalSource,
    reschedule() {
      if (running && !activeRun && !pageHidden()) schedule()
    },
  }
}

export function usePoller(options: PollerOptions & { autoStart?: boolean }): Poller {
  const poller = createPoller(options)
  if (getCurrentInstance()) {
    onScopeDispose(() => poller.stop())
    if (options.autoStart !== false) onMounted(() => poller.start())
  } else if (options.autoStart !== false) {
    poller.start()
  }
  return poller
}
