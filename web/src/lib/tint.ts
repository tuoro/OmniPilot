/**
 * 浅色主题的背景光：只从影片里取色相，明度和浓度固定。
 * 直接把画面盖白会发灰发脏，这样每部影片都一样干净、一样淡。
 */

const LIGHTNESS = 0.952
const CHROMA = 0.026
/** 画面几乎没有颜色时用的中性冷光。 */
const NEUTRAL_HUE = 265
const SIZE = 24

const cache = new Map<string, Promise<string>>()

/** sRGB → OKLab 的 a、b 分量（只需要色相和浓度）。 */
function chroma(r: number, g: number, b: number): [number, number] {
  const lin = (value: number): number => {
    const x = value / 255
    return x <= 0.04045 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4
  }
  const [R, G, B] = [lin(r), lin(g), lin(b)]
  const l = Math.cbrt(0.4122 * R + 0.5363 * G + 0.0815 * B)
  const m = Math.cbrt(0.2119 * R + 0.6807 * G + 0.1074 * B)
  const s = Math.cbrt(0.0883 * R + 0.2817 * G + 0.63 * B)
  return [1.978 * l - 2.4286 * m + 0.4506 * s, 0.0259 * l + 0.7828 * m - 0.8087 * s]
}

/** 一块区域的平均色；越鲜艳的像素权重越大。 */
function tone(data: Uint8ClampedArray, from: number, to: number): string {
  let a = 0
  let b = 0
  let weight = 0
  for (let y = 0; y < SIZE; y += 1) {
    for (let x = from; x < to; x += 1) {
      const i = (y * SIZE + x) * 4
      const [pa, pb] = chroma(data[i] ?? 0, data[i + 1] ?? 0, data[i + 2] ?? 0)
      const w = Math.hypot(pa, pb)
      a += pa * w
      b += pb * w
      weight += w
    }
  }
  const strength = weight > 0 ? Math.hypot(a, b) / weight : 0
  const hue = strength > 0.012 ? (Math.atan2(b, a) * 180) / Math.PI : NEUTRAL_HUE
  const amount = CHROMA * Math.min(1, 0.4 + strength / 0.09)
  return `oklch(${LIGHTNESS} ${amount.toFixed(4)} ${hue.toFixed(1)})`
}

async function read(url: string): Promise<string> {
  const image = new Image()
  image.crossOrigin = 'anonymous'
  image.src = url
  await image.decode()
  const canvas = document.createElement('canvas')
  canvas.width = canvas.height = SIZE
  const context = canvas.getContext('2d', { willReadFrequently: true })
  if (!context) return ''
  context.drawImage(image, 0, 0, SIZE, SIZE)
  const { data } = context.getImageData(0, 0, SIZE, SIZE)
  const left = tone(data, 0, SIZE / 2)
  const right = tone(data, SIZE / 2, SIZE)
  return [
    `radial-gradient(75% 85% at 4% 0%, ${left}, transparent)`,
    `radial-gradient(70% 75% at 100% 4%, ${right}, transparent)`,
  ].join(', ')
}

/** 读不到画面时返回空字符串，页面就保持素底。 */
export function lightTint(url: string): Promise<string> {
  let pending = cache.get(url)
  if (!pending) {
    pending = read(url).catch(() => '')
    cache.set(url, pending)
  }
  return pending
}
