import { onBeforeUnmount, nextTick, ref, watch, type Ref } from 'vue'
import { prefersReducedMotion } from './motion'
import { lockPage, unlockPage } from './pageScroll'

export type InertTarget = string | HTMLElement | null | undefined

export interface ModalOverlayOptions {
  open: () => boolean
  onClose: () => void
  dialogRef: Ref<HTMLElement | null>
  inertTarget: () => InertTarget
}

export interface ModalOverlayController {
  rendered: Ref<boolean>
  active: Ref<boolean>
  requestClose: () => void
  onBackdrop: () => void
}

export function resolveElement(target: InertTarget): HTMLElement | null {
  if (!target) return null
  if (typeof target === 'string') return document.querySelector<HTMLElement>(target)
  return target.isConnected ? target : null
}

export function getFocusable(root: HTMLElement): HTMLElement[] {
  const selector =
    'a[href],button:not([disabled]),input:not([disabled]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex="-1"])'
  return Array.from(root.querySelectorAll<HTMLElement>(selector)).filter(
    (element) => !element.hasAttribute('inert') && element.getClientRects().length > 0,
  )
}

export function trapTabKey(event: KeyboardEvent, root: HTMLElement): void {
  if (event.key !== 'Tab') return
  const items = getFocusable(root)
  if (items.length === 0) {
    event.preventDefault()
    root.focus({ preventScroll: true })
    return
  }
  const first = items[0]
  const last = items[items.length - 1]
  const active = document.activeElement
  if (!root.contains(active)) {
    event.preventDefault()
    first.focus({ preventScroll: true })
    return
  }
  if (event.shiftKey && (active === first || active === root)) {
    event.preventDefault()
    last.focus({ preventScroll: true })
  } else if (!event.shiftKey && active === last) {
    event.preventDefault()
    first.focus({ preventScroll: true })
  }
}

/**
 * Shared modal choreography: mount before animating, keep the outside content
 * inert, trap Tab inside the dialog, then restore focus after the close motion.
 */
export function useModalOverlay(options: ModalOverlayOptions): ModalOverlayController {
  const rendered = ref(false)
  const active = ref(false)
  let timer: number | undefined
  let lastFocus: HTMLElement | null = null
  let inertElement: HTMLElement | null = null
  let previousInert = false

  const clearTimer = (): void => {
    if (timer !== undefined) {
      window.clearTimeout(timer)
      timer = undefined
    }
  }

  const restoreInert = (): void => {
    if (inertElement) {
      inertElement.inert = previousInert
      inertElement = null
      unlockPage()
    }
  }

  const onKeydown = (event: KeyboardEvent): void => {
    if (!active.value) return
    if (event.key === 'Escape') {
      event.preventDefault()
      options.onClose()
      return
    }
    const dialog = options.dialogRef.value
    if (dialog && event.key === 'Tab') trapTabKey(event, dialog)
  }

  const startOpen = async (): Promise<void> => {
    clearTimer()
    if (!rendered.value) {
      lastFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null
    }
    restoreInert()
    rendered.value = true
    await nextTick()
    if (!options.open()) return

    const target = resolveElement(options.inertTarget())
    if (target) {
      inertElement = target
      previousInert = target.inert
      target.inert = true
      lockPage()
    }
    const dialog = options.dialogRef.value
    if (dialog) dialog.focus({ preventScroll: true })
    document.addEventListener('keydown', onKeydown)
    requestAnimationFrame(() => {
      if (options.open()) active.value = true
    })
  }

  const finishClose = (): void => {
    active.value = false
    document.removeEventListener('keydown', onKeydown)
    clearTimer()
    const delay = prefersReducedMotion() ? 0 : 430
    timer = window.setTimeout(() => {
      rendered.value = false
      restoreInert()
      const target = lastFocus
      lastFocus = null
      if (target?.isConnected) target.focus({ preventScroll: true })
    }, delay)
  }

  watch(
    options.open,
    (open) => {
      if (open) void startOpen()
      else if (rendered.value) finishClose()
    },
    { immediate: true },
  )

  onBeforeUnmount(() => {
    clearTimer()
    document.removeEventListener('keydown', onKeydown)
    restoreInert()
    const target = lastFocus
    lastFocus = null
    if (target?.isConnected) target.focus({ preventScroll: true })
  })

  return {
    rendered,
    active,
    requestClose: options.onClose,
    onBackdrop: options.onClose,
  }
}
