/**
 * 浅色主题的颜色：只从影片里取色相，明度和浓度固定。
 * 直接把画面盖白会发灰发脏，这样每部影片都一样干净、一样淡。
 */

const LIGHTNESS = 0.952
const CHROMA = 0.026
/** 画面几乎没有颜色时用的中性冷光。 */
const NEUTRAL_HUE = 265
const SIZE = 24

/** sRGB → OKLab。 */
function oklab(r: number, g: number, b: number): [number, number, number] {
  const lin = (value: number): number => {
    const x = value / 255
    return x <= 0.04045 ? x / 12.92 : ((x + 0.055) / 1.055) ** 2.4
  }
  const [R, G, B] = [lin(r), lin(g), lin(b)]
  const l = Math.cbrt(0.4122 * R + 0.5363 * G + 0.0815 * B)
  const m = Math.cbrt(0.2119 * R + 0.6807 * G + 0.1074 * B)
  const s = Math.cbrt(0.0883 * R + 0.2817 * G + 0.63 * B)
  return [
    0.2105 * l + 0.7936 * m - 0.0041 * s,
    1.978 * l - 2.4286 * m + 0.4506 * s,
    0.0259 * l + 0.7828 * m - 0.8087 * s,
  ]
}

interface Tone {
  hue: number
  /** 画面有多鲜艳，0 到 1。 */
  vivid: number
  /** 平均明度，0 到 1。 */
  light: number
}

/** 一块区域的主色相；越鲜艳的像素权重越大。 */
function tone(data: Uint8ClampedArray, left: number, right: number, top = 0): Tone {
  let a = 0
  let b = 0
  let weight = 0
  let light = 0
  for (let y = top; y < SIZE; y += 1) {
    for (let x = left; x < right; x += 1) {
      const i = (y * SIZE + x) * 4
      const [pl, pa, pb] = oklab(data[i] ?? 0, data[i + 1] ?? 0, data[i + 2] ?? 0)
      const w = Math.hypot(pa, pb)
      a += pa * w
      b += pb * w
      weight += w
      light += pl
    }
  }
  const strength = weight > 0 ? Math.hypot(a, b) / weight : 0
  return {
    hue: strength > 0.012 ? (Math.atan2(b, a) * 180) / Math.PI : NEUTRAL_HUE,
    vivid: Math.min(1, 0.4 + strength / 0.09),
    light: light / ((right - left) * (SIZE - top)),
  }
}

function color({ hue, vivid }: Tone, lightness: number, amount: number): string {
  return `oklch(${lightness} ${(amount * vivid).toFixed(4)} ${hue.toFixed(1)})`
}

async function pixels(url: string): Promise<Uint8ClampedArray> {
  const image = new Image()
  image.crossOrigin = 'anonymous'
  image.src = url
  await image.decode()
  const canvas = document.createElement('canvas')
  canvas.width = canvas.height = SIZE
  const context = canvas.getContext('2d', { willReadFrequently: true })
  if (!context) throw new Error('canvas unavailable')
  context.drawImage(image, 0, 0, SIZE, SIZE)
  return context.getImageData(0, 0, SIZE, SIZE).data
}

/** 每张图只算一次；读不到画面时返回空字符串，由样式里的默认颜色兜底。 */
function cached(build: (data: Uint8ClampedArray) => string): (url: string) => Promise<string> {
  const results = new Map<string, Promise<string>>()
  return (url) => {
    let pending = results.get(url)
    if (!pending) {
      pending = pixels(url).then(build, () => '')
      results.set(url, pending)
    }
    return pending
  }
}

/** 整页的背景光。 */
export const lightTint = cached((data) =>
  [
    `radial-gradient(75% 85% at 4% 0%, ${color(tone(data, 0, SIZE / 2), LIGHTNESS, CHROMA)}, transparent)`,
    `radial-gradient(70% 75% at 100% 4%, ${color(tone(data, SIZE / 2, SIZE), LIGHTNESS, CHROMA)}, transparent)`,
  ].join(', '),
)

/** 深色主题的页面底色：和氛围光顶部差不多的颜色，画面越暗它越暗，见 AmbientLight.vue。 */
export const darkTint = cached((data) => {
  const base = tone(data, 0, SIZE)
  const lightness = Math.min(0.27, base.light * 0.42)
  return color(base, Number(lightness.toFixed(3)), lightness * 0.185)
})

/**
 * 首页大图下缘：先融进影片自己的颜色，再变淡到页面底色。
 * 深色直接淡到白色，中间一定会经过灰。
 */
export const heroFade = cached((data) => {
  const base = tone(data, 0, SIZE, SIZE / 2)
  return `linear-gradient(transparent, ${color(base, 0.3, 0.055)} 24%, ${color(base, 0.52, 0.085)} 44%, ${color(base, 0.78, 0.065)} 62%, ${color(base, 0.92, 0.03)} 80%, transparent)`
})
