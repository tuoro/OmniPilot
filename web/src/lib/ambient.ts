import { reactive } from 'vue'
import { AMBIENT_IMAGES } from './demoAssets'
import { Glass } from './glass'

export interface AmbientLayerState {
  image: string
  opacity: number
  active: boolean
}

interface AmbientState {
  layers: [AmbientLayerState, AmbientLayerState]
  index: 0 | 1
  visible: boolean
  key: string
}

export const ambientState = reactive<AmbientState>({
  layers: [
    { image: '', opacity: 0, active: false },
    { image: '', opacity: 0, active: false },
  ],
  index: 0,
  visible: false,
  key: '',
})

/**
 * Cross-fades the enlarged, blurred page colours. Passing an unknown id or no id
 * clears the light completely instead of leaving the previous page's colours on screen.
 */
export function amb(id: string | null | undefined, opacity = 0.5): void {
  const url = id ? AMBIENT_IMAGES[id as keyof typeof AMBIENT_IMAGES] : undefined
  if (!url) {
    clearAmbient()
    return
  }

  const key = `${id}:${opacity}`
  if (ambientState.key === key) return
  ambientState.key = key

  const nextIndex: 0 | 1 = ambientState.index === 0 ? 1 : 0
  const previous = ambientState.layers[ambientState.index]
  const next = ambientState.layers[nextIndex]
  previous.active = false
  next.image = url
  next.opacity = opacity
  next.active = true
  ambientState.index = nextIndex
  ambientState.visible = true
  Glass.poke(600)
}

export function clearAmbient(): void {
  if (!ambientState.visible && !ambientState.key) return
  ambientState.key = ''
  ambientState.visible = false
  ambientState.layers.forEach((layer) => {
    layer.active = false
  })
  Glass.poke(600)
}
