import type { IconName } from '../Icon.vue'

export type HeroButtonState = 'idle' | 'loading' | 'success' | 'error'

export interface HeroSlide {
  key: string
  title: string
  /** 手机竖版海报（w780）。 */
  poster: string | null
  /** 电脑/平板背景图（w1280 或 original）。 */
  backdrop: string | null
  meta: string[]
  /** 一句简介：优先用宣传语。 */
  line: string
  badges: string[]
  primaryLabel: string
  primaryIcon?: IconName
  primaryState?: HeroButtonState
  primaryLoadingText?: string
  primarySuccessText?: string
  primaryErrorText?: string
  primaryDisabled?: boolean
  secondaryLabel: string
  secondaryIcon?: IconName
  secondaryDisabled?: boolean
  note: string
  errorText?: string
}
