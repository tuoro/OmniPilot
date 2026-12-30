import { Glass, small } from './glass'

interface InkThing {
  e: HTMLElement
  image: HTMLImageElement | null
  r: DOMRect
}

interface ThumbInfo {
  c?: HTMLCanvasElement
}

const thumbs = new Map<string, ThumbInfo>()
const probeCanvas = Object.assign(document.createElement('canvas'), { width: 12, height: 4 })
const probe = probeCanvas.getContext('2d', { willReadFrequently: true })

function thumb(image: HTMLImageElement): HTMLCanvasElement | undefined {
  const url = image.currentSrc || image.src
  let entry = thumbs.get(url)
  if (!entry && image.complete && image.naturalWidth) {
    entry = {}
    thumbs.set(url, entry)
    const target = entry
    small(image, 64)
      .then((canvas) => {
        target.c = canvas
        inkSoon(30)
      })
      .catch(() => {
        thumbs.delete(url)
      })
  }
  return entry?.c
}

function isPhone(): boolean {
  return (document.querySelector<HTMLElement>('.app')?.clientWidth ?? innerWidth) <= 700
}

/**
 * Light-theme only: sample the brightness behind each row of glass controls.
 * A row keeps one decision, with hysteresis (dark under .46, back above .54).
 */
export function ink(): void {
  const app = document.querySelector<HTMLElement>('.app')
  const page = document.querySelector<HTMLElement>('#page')
  if (!app || !page || !probe) return

  const light = document.documentElement.dataset.skin === 'light'
  const things: InkThing[] = []

  if (light) {
    const seen = new Set<HTMLElement>()
    const addImage = (image: HTMLImageElement): void => {
      if (seen.has(image)) return
      seen.add(image)
      things.push({ e: image, image, r: image.getBoundingClientRect() })
    }

    page.querySelectorAll<HTMLImageElement>('img:not(.lg):not(.lt)').forEach(addImage)
    page.querySelectorAll<HTMLElement>('[data-glass-source]').forEach((element) => {
      if (element instanceof HTMLImageElement) {
        addImage(element)
        return
      }
      if (element.closest('.hm')) return
      const image = element.querySelector<HTMLImageElement>('img')
      if (!image || seen.has(image)) return
      seen.add(image)
      things.push({ e: element, image, r: element.getBoundingClientRect() })
    })
    page.querySelectorAll<HTMLElement>('.code').forEach((element) => {
      if (seen.has(element)) return
      seen.add(element)
      things.push({ e: element, image: null, r: element.getBoundingClientRect() })
    })
  }

  const hero = !isPhone() ? document.querySelector<HTMLImageElement>('.hr button.on img') : null
  const focus = Number.parseFloat(hero?.dataset.focus ?? '') || 0.5
  const over = app.classList.contains('onpic')
  const veiled = document.querySelector<HTMLElement>('.edge')?.classList.contains('on') ?? false

  const lum = (g: DOMRect, W = 12, H = 4): number => {
    const kx = W / g.width
    const ky = H / g.height
    probe.fillStyle = '#f3f3f6'
    probe.fillRect(0, 0, W, H)
    for (const thing of things) {
      const r = thing.r
      if (r.right <= g.left || r.left >= g.right || r.bottom <= g.top || r.top >= g.bottom) continue
      const at: readonly [number, number, number, number] = [
        (r.left - g.left) * kx,
        (r.top - g.top) * ky,
        r.width * kx,
        r.height * ky,
      ]
      if (thing.e.classList.contains('code')) {
        probe.fillStyle = '#0c0c10'
        probe.fillRect(at[0], at[1], at[2], at[3])
        continue
      }
      const top = thing.e.closest<HTMLElement>('.hm')
      const sourceImage = top && hero ? hero : thing.image
      if (!sourceImage) continue
      const sample = thumb(sourceImage)
      if (!sample) continue
      const scale = Math.max(r.width / sample.width, r.height / sample.height)
      const drawWidth = r.width / scale
      const drawHeight = r.height / scale
      probe.drawImage(
        sample,
        (sample.width - drawWidth) * (top ? focus : 0.5),
        (sample.height - drawHeight) / 2,
        drawWidth,
        drawHeight,
        at[0],
        at[1],
        at[2],
        at[3],
      )
      if (top) {
        probe.fillStyle = 'rgba(0,0,0,.2)'
        probe.fillRect(at[0], at[1], at[2], at[3])
      }
    }
    const data = probe.getImageData(0, 0, W, H).data
    let value = 0
    for (let i = 0; i < data.length; i += 4) {
      value +=
        0.2126 * (data[i] ?? 0) + 0.7152 * (data[i + 1] ?? 0) + 0.0722 * (data[i + 2] ?? 0)
    }
    return value / 255 / W / H
  }

  const phone = isPhone()
  const rows: readonly (readonly [string, string])[] =
    phone && app.classList.contains('min')
      ? [['.tabs,.orb,.live:not(.off)', '.tabs,.orb,.live']]
      : [
          ['.nav,.cmdk,.av', '.top'],
          ['.tabs,.orb', '.tabs,.orb'],
          ['.live:not(.ex)', '.live'],
        ]

  for (const [who, on] of rows) {
    let sum = 0
    let count = 0
    if (light) {
      app.querySelectorAll<HTMLElement>(who).forEach((element) => {
        const rect = element.getBoundingClientRect()
        const area = rect.width * rect.height
        if (area > 0) {
          sum += lum(rect) * area
          count += area
        }
      })
    }
    const row = Array.from(app.querySelectorAll<HTMLElement>(on)).filter(
      (element) => !element.classList.contains('pi'),
    )
    const average = count > 0 ? sum / count : 0
    const value = veiled && on === '.top' ? (over ? average * 0.6 : average * 0.6 + 0.38) : average
    const wasDark = row[0]?.classList.contains('dk') ?? false
    const dark = count > 0 && (value < 0.46 || (wasDark && value <= 0.54))
    row.forEach((element) => element.classList.toggle('dk', dark))
  }
  Glass.poke()
}

let inkTimer = 0

export function inkSoon(ms = 90): void {
  if (inkTimer) return
  inkTimer = window.setTimeout(() => {
    inkTimer = 0
    ink()
  }, ms)
}

export function startInk(): () => void {
  const page = document.querySelector<HTMLElement>('#page')
  if (!page) return () => undefined
  const onLoad = (): void => {
    inkSoon(30)
  }
  page.addEventListener('load', onLoad, true)
  const interval = window.setInterval(ink, 1000)
  inkSoon(30)
  return () => {
    page.removeEventListener('load', onLoad, true)
    window.clearInterval(interval)
    if (inkTimer) {
      window.clearTimeout(inkTimer)
      inkTimer = 0
    }
  }
}
