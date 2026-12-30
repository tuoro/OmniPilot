<script setup lang="ts">
import {
  computed,
  nextTick,
  onBeforeUnmount,
  reactive,
  ref,
  watch,
  type CSSProperties,
} from 'vue'
import { getSpringEasing, prefersReducedMotion } from '../lib/motion'
import { getFocusable, trapTabKey } from '../lib/overlay'

const props = defineProps<{
  open: boolean
  anchor: HTMLElement | null
  ariaLabel: string
  width?: number
}>()

const emit = defineEmits<{
  'update:open': [value: boolean]
  close: []
}>()

const root = ref<HTMLElement | null>(null)
const rendered = ref(false)
let restoreFocus = true
const position = reactive({
  left: 0,
  top: 0,
  maxHeight: 0,
  ox: '50%',
  oy: '0%',
})

const popStyle = computed<CSSProperties>(() => ({
  left: `${position.left}px`,
  top: `${position.top}px`,
  maxHeight: position.maxHeight > 0 ? `${position.maxHeight}px` : undefined,
  width: props.width ? `${props.width}px` : undefined,
  '--ox': position.ox,
  '--oy': position.oy,
}))

function close(): void {
  if (!props.open) return
  emit('update:open', false)
  emit('close')
}

function focusAnchor(): void {
  if (!restoreFocus) return
  const anchor = props.anchor
  if (!anchor) return
  if (anchor.matches('button,a,input,[tabindex]')) {
    anchor.focus({ preventScroll: true })
    return
  }
  anchor.querySelector<HTMLElement>('button,a,input,[tabindex]')?.focus({ preventScroll: true })
}

function updatePosition(): void {
  if (!props.open || !props.anchor) return
  const pop = root.value
  if (!pop) return
  const app = pop.closest<HTMLElement>('.app') ?? document.querySelector<HTMLElement>('.app')
  if (!app) return
  const appRect = app.getBoundingClientRect()
  const scale = app.offsetWidth ? appRect.width / app.offsetWidth || 1 : 1
  const anchorRect = props.anchor.getBoundingClientRect()
  const ax = (anchorRect.left - appRect.left) / scale
  const ay = (anchorRect.top - appRect.top) / scale
  const aw = anchorRect.width / scale
  const ah = anchorRect.height / scale
  const appWidth = app.clientWidth
  const appHeight = app.clientHeight
  const width = pop.offsetWidth
  const naturalHeight = pop.offsetHeight
  const left = Math.min(Math.max(ax + aw - width, 12), Math.max(12, appWidth - width - 12))
  const down = appHeight - (ay + ah) - 20
  const up = naturalHeight > down && ay > down
  const maxHeight = Math.max(120, up ? ay - 20 : down)
  const height = Math.min(naturalHeight, maxHeight)
  const rawTop = up ? ay - height - 8 : ay + ah + 8
  const top = Math.min(Math.max(rawTop, 12), Math.max(12, appHeight - height - 12))

  position.left = left
  position.top = top
  position.maxHeight = maxHeight
  position.ox = `${ax + aw / 2 - left}px`
  position.oy = up ? '100%' : '0%'
}

function playOpen(): void {
  const pop = root.value
  if (!pop || prefersReducedMotion()) return
  pop.animate(
    [
      { opacity: 0, transform: 'scale(0.9)' },
      { opacity: 1, transform: 'none' },
    ],
    { duration: 220, easing: getSpringEasing() },
  )
}

function focusInitial(): void {
  const pop = root.value
  if (!pop) return
  const first = getFocusable(pop)[0]
  ;(first ?? pop).focus({ preventScroll: true })
}

function onDocumentPointerDown(event: PointerEvent): void {
  if (!props.open) return
  const target = event.target
  if (!(target instanceof Node)) return
  if (root.value?.contains(target)) return
  if (props.anchor?.contains(target)) return
  restoreFocus = false
  close()
}

function onDocumentKeydown(event: KeyboardEvent): void {
  if (!props.open || !rendered.value) return
  const pop = root.value
  if (!pop) return
  if (event.key === 'Escape') {
    event.preventDefault()
    close()
    return
  }
  if (event.key === 'Tab') {
    trapTabKey(event, pop)
    return
  }
  if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
    const items = getFocusable(pop)
    if (items.length === 0) return
    const active = document.activeElement instanceof HTMLElement ? document.activeElement : null
    const current = active ? items.indexOf(active) : -1
    let next: number
    if (event.key === 'ArrowDown') next = current < 0 ? 0 : (current + 1) % items.length
    else next = current <= 0 ? items.length - 1 : current - 1
    event.preventDefault()
    items[next]?.focus({ preventScroll: true })
  }
}

function bindListeners(): void {
  document.addEventListener('pointerdown', onDocumentPointerDown, true)
  document.addEventListener('keydown', onDocumentKeydown)
  document.addEventListener('scroll', updatePosition, true)
  window.addEventListener('resize', updatePosition)
}

function unbindListeners(): void {
  document.removeEventListener('pointerdown', onDocumentPointerDown, true)
  document.removeEventListener('keydown', onDocumentKeydown)
  document.removeEventListener('scroll', updatePosition, true)
  window.removeEventListener('resize', updatePosition)
}

async function handleOpen(): Promise<void> {
  restoreFocus = true
  rendered.value = true
  await nextTick()
  if (!props.open) return
  root.value?.getAnimations().forEach((animation) => animation.cancel())
  updatePosition()
  playOpen()
  focusInitial()
  bindListeners()
  requestAnimationFrame(updatePosition)
}

function handleClose(): void {
  unbindListeners()
  const pop = root.value
  if (!pop || prefersReducedMotion()) {
    rendered.value = false
    focusAnchor()
    return
  }
  const animation = pop.animate(
    [
      { opacity: 1, transform: 'none' },
      { opacity: 0, transform: 'scale(0.95)' },
    ],
    { duration: 110, fill: 'forwards' },
  )
  animation.finished
    .then(() => {
      if (!props.open) {
        rendered.value = false
        focusAnchor()
      }
    })
    .catch(() => undefined)
}

watch(
  () => props.open,
  (open) => {
    if (open) void handleOpen()
    else if (rendered.value) handleClose()
  },
  { immediate: true },
)

watch(
  () => props.anchor,
  () => {
    if (props.open) void nextTick(updatePosition)
  },
)

watch(
  () => props.width,
  () => {
    if (props.open) void nextTick(updatePosition)
  },
)

onBeforeUnmount(() => {
  unbindListeners()
})
</script>

<template>
  <Teleport to="#app-overlays">
    <div
      v-if="rendered"
      ref="root"
      class="pop glass pan"
      role="menu"
      :aria-label="ariaLabel"
      tabindex="-1"
      :style="popStyle"
    >
      <slot />
    </div>
  </Teleport>
</template>
