const FALLBACK_SPRING =
  'linear(0, 0.054, 0.175, 0.318, 0.459, 0.585, 0.69, 0.775, 0.841, 0.89, 0.926, 0.952, 0.97, 0.983, 0.991, 0.996, 1)'

export interface AnimateSwapOptions {
  smoothWidth?: boolean
}

export function prefersReducedMotion(): boolean {
  return (
    typeof window !== 'undefined' &&
    typeof window.matchMedia === 'function' &&
    window.matchMedia('(prefers-reduced-motion: reduce)').matches
  )
}

export function getSpringEasing(): string {
  if (typeof window === 'undefined' || typeof document === 'undefined') return FALLBACK_SPRING
  const value = getComputedStyle(document.documentElement).getPropertyValue('--spring').trim()
  return value || FALLBACK_SPRING
}

/**
 * Typed port of the reference swap choreography: 70 ms blur-out, content swap,
 * then 130 ms blur-in. Width changes use the shared spring transition.
 */
export async function animateSwap(
  el: HTMLElement | null,
  html: string,
  options: AnimateSwapOptions = {},
): Promise<void> {
  if (!el) return
  const calm = prefersReducedMotion()
  const previous = el.firstElementChild
  el.dataset.sw = html

  if (previous && !calm) {
    await previous
      .animate(
        [
          { opacity: 1, filter: 'blur(0)' },
          { opacity: 0, filter: 'blur(4px)' },
        ],
        { duration: 70 },
      )
      .finished.catch(() => undefined)
  }

  if (!el.isConnected || el.dataset.sw !== html) return

  const oldWidth = el.offsetWidth
  el.innerHTML = html

  const smoothWidth =
    options.smoothWidth ?? (el.classList.contains('btn') && !el.closest('.best'))
  if (smoothWidth) {
    el.style.width = 'auto'
    const nextWidth = el.offsetWidth
    el.style.width = `${oldWidth}px`
    void el.offsetWidth
    el.style.width = `${nextWidth}px`
    window.setTimeout(() => {
      if (el.isConnected) el.style.width = ''
    }, 360)
  }

  const next = el.firstElementChild
  if (next && !calm) {
    next.animate(
      [
        { opacity: 0, filter: 'blur(4px)', transform: 'translateY(2px)' },
        { opacity: 1, filter: 'blur(0)', transform: 'none' },
      ],
      { duration: 130 },
    )
  }
}

/**
 * Moves the independent lens pill and runs the 420 ms stretch keyframes.
 * The previous left edge is kept on the pill itself, matching the reference.
 */
export function animateSegmentPill(
  pill: HTMLElement,
  target: HTMLElement | null,
  root: HTMLElement | null = pill.parentElement,
): void {
  if (!target || !target.offsetWidth) {
    pill.style.width = '0px'
    return
  }

  const first = !pill.dataset.r
  const from = Number(pill.dataset.r ?? 0)
  const way = Math.abs(target.offsetLeft - from)

  if (first) root?.classList.add('nt')
  else if (way > 4 && !prefersReducedMotion()) {
    pill.animate(
      [
        { scale: '1 1', offset: 0 },
        { scale: `${1 + Math.min(0.34, way / 520)} .82`, offset: 0.34 },
        { scale: '.97 1.05', offset: 0.74 },
        { scale: '1 1', offset: 1 },
      ],
      { duration: 420, easing: 'ease-in-out' },
    )
  }

  pill.style.width = `${target.offsetWidth}px`
  pill.style.translate = `${target.offsetLeft}px`
  pill.dataset.r = String(target.offsetLeft || 0.1)

  if (first) requestAnimationFrame(() => root?.classList.remove('nt'))
}

/**
 * FLIP list choreography: moved rows glide for 380 ms, new rows enter from
 * 10 px below over 300 ms with a capped 26 ms stagger.
 */
export function flip(list: HTMLElement | null, mutate: () => void): void {
  const before = new Map<string, number>()
  if (list) {
    list.querySelectorAll<HTMLElement>('[data-k]').forEach((element) => {
      const key = element.dataset.k
      if (key != null) before.set(key, element.getBoundingClientRect().top)
    })
  }

  mutate()

  if (!list || prefersReducedMotion()) return

  const app = list.closest<HTMLElement>('.app')
  const appScale =
    app && app.offsetWidth ? app.getBoundingClientRect().width / app.offsetWidth || 1 : 1
  const spring = getSpringEasing()
  let added = 0

  list.querySelectorAll<HTMLElement>('[data-k]').forEach((element) => {
    const key = element.dataset.k
    if (key == null) return
    const oldTop = before.get(key)
    if (oldTop == null) {
      element.animate(
        [
          { opacity: 0, transform: 'translateY(10px)' },
          { opacity: 1, transform: 'none' },
        ],
        {
          duration: 300,
          delay: Math.min(added++ * 26, 160),
          easing: spring,
          fill: 'backwards',
        },
      )
      return
    }
    const delta = (oldTop - element.getBoundingClientRect().top) / appScale
    if (Math.abs(delta) > 1) {
      element.animate(
        [{ transform: `translateY(${delta}px)` }, { transform: 'none' }],
        { duration: 380, easing: spring },
      )
    }
  })
}
