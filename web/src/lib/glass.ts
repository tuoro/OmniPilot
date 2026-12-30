const sleep = (ms: number): Promise<void> =>
  new Promise((resolve) => {
    window.setTimeout(resolve, ms)
  })

/**
 * A small copy of a picture. Safari may draw a picture blank for a moment even
 * after decode(), so inspect the result and retry a few times.
 */
export async function small(im: HTMLImageElement, max: number): Promise<HTMLCanvasElement> {
  await im.decode()
  const scale = Math.min(1, max / Math.max(im.naturalWidth, im.naturalHeight))
  const canvas = document.createElement('canvas')
  canvas.width = Math.max(1, Math.round(im.naturalWidth * scale))
  canvas.height = Math.max(1, Math.round(im.naturalHeight * scale))
  const context = canvas.getContext('2d', { willReadFrequently: true })
  if (!context) return canvas
  for (let attempt = 0; attempt < 40; attempt += 1) {
    context.drawImage(im, 0, 0, canvas.width, canvas.height)
    if (context.getImageData(canvas.width >> 1, canvas.height >> 1, 1, 1).data[3]) break
    await sleep(50)
  }
  return canvas
}

interface GlassSource {
  u: string
  x: number
  y: number
  w: number
  h: number
  r: number
  o: number
  f: number
  z: number
  dim: number
  fill?: boolean
  flat?: boolean
}

interface TextureInfo {
  w: number
  h: number
  t?: WebGLTexture
}

interface UniformMap {
  [name: string]: WebGLUniformLocation | null
}

interface ShaderProgram {
  p: WebGLProgram
  u: UniformMap
}

interface GlassTone {
  tone: readonly [number, number, number]
  tint: readonly [number, number, number, number]
  lit: number
  shade: number
  press: number
}

interface GlassEntry {
  bez: number
  amt: number
  bare?: boolean
  c: HTMLCanvasElement
  g: CanvasRenderingContext2D
  key: string
  observer: MutationObserver
}

const VERTEX_SHADER =
  'attribute vec2 p;uniform vec4 r;uniform float up;varying vec2 v;void main(){v=p;vec2 q=(r.xy+p*r.zw)*2.-1.;gl_Position=vec4(q.x,q.y*up,0.,1.);}'
const PICTURE_SHADER =
  'precision mediump float;varying vec2 v;uniform sampler2D t;uniform vec4 c,flat_;uniform vec3 k;uniform float o,dim;void main(){vec2 q=abs(v*k.xy-k.xy*.5)-(k.xy*.5-k.z);float a=clamp(k.z-length(max(q,0.))-min(max(q.x,q.y),0.)+.5,0.,1.)*o;vec3 x=mix(texture2D(t,c.xy+v*c.zw).rgb*dim,flat_.rgb,flat_.a);gl_FragColor=vec4(x*a,a);}'
const RIM_SHADER = `precision highp float;varying vec2 v;uniform sampler2D t;uniform vec2 s,used;uniform float pad,rad,bez,amt,px,lit,shade,bare,press;uniform vec3 tone;uniform vec4 tint,veil;uniform vec2 vy;
vec3 at(vec2 o){return texture2D(t,(v*s+pad-o)/(s+2.*pad)*used).rgb;}
void main(){vec2 p=v*s-s*.5,q=abs(p)-(s*.5-rad),m=max(q,0.);float l=length(m),d=rad-l-min(max(q.x,q.y),0.);
vec2 n=l>.001?m/l*sign(p):q.x>q.y?vec2(sign(p.x),0.):vec2(0.,sign(p.y));float h=clamp(1.-d/bez,0.,1.),b=h*h*(1.6-.6*h)*amt;
vec3 c=vec3(at(n*b).r,at(n*b*.955).g,at(n*b*.91).b);c=mix(c,veil.rgb,veil.a*clamp(1.-(vy.x+v.y*s.y)/vy.y,0.,1.));
c=mix(vec3(dot(c,vec3(.213,.715,.072))),c,tone.x);c=((c-.5)*tone.y+.5)*tone.z*(1.+.3*h*h);c=clamp(c,0.,1.);c*=1.-press*dot(c,vec3(.213,.715,.072));c=mix(c,tint.rgb,tint.a);
float f=dot(n,vec2(-.5,-.866)),key=max(f,0.)*mix(1.,.45,v.x),back=max(-f,0.)*mix(.4,1.,v.x);
float line=exp(-d*d/1.1),soft=exp(-d/4.2),g=(line*(.95*pow(key,1.4)+.6*back*back+.05)+soft*(.3*key*key+.2*back*back))*lit;
c*=1.-shade*soft*(1.-key);float a=smoothstep(.1,.7,h)*(1.-bare),k=clamp(d*px+.5,0.,1.);g=min(g,1.);gl_FragColor=vec4((c*a*(1.-g)+g)*k,(a*(1.-g)+g)*k);}`

// saturate, contrast, brightness of the rim: clearer and brighter than the middle (--g-bf), since no text sits on it
const TONE: Record<'d' | 'l', GlassTone> = {
  d: {
    tone: [1.7, 0.88, 0.92],
    tint: [0.5, 0.5, 0.56, 0.06],
    lit: 1,
    shade: 0.16,
    press: 0.44,
  },
  l: {
    tone: [1.7, 0.7, 1.2],
    tint: [1, 1, 1, 0.12],
    lit: 1,
    shade: 0.14,
    press: 0,
  },
}

const els = new Map<HTMLElement, GlassEntry>()
const tx = new Map<string, TextureInfo>()
const out = document.createElement('canvas')

let gl: WebGLRenderingContext | null = null
let pic: ShaderProgram | null = null
let rim: ShaderProgram | null = null
let fbo: WebGLFramebuffer | null = null
let room: WebGLTexture | null = null
let roomWidth = 0
let roomHeight = 0
let raf = 0
let until = 0
let appRoot: HTMLElement | null = null

function getApp(): HTMLElement | null {
  if (appRoot?.isConnected) return appRoot
  appRoot = document.querySelector<HTMLElement>('.app')
  return appRoot
}

function program(fragmentSource: string): ShaderProgram {
  if (!gl) throw new Error('glass shader unavailable')
  const context = gl
  const p = context.createProgram()
  if (!p) throw new Error('glass program')
  const shader = (type: number, source: string): void => {
    const shaderObject = context.createShader(type)
    if (!shaderObject) throw new Error('glass shader')
    context.shaderSource(shaderObject, source)
    context.compileShader(shaderObject)
    context.attachShader(p, shaderObject)
  }
  shader(context.VERTEX_SHADER, VERTEX_SHADER)
  shader(context.FRAGMENT_SHADER, fragmentSource)
  context.bindAttribLocation(p, 0, 'p')
  context.linkProgram(p)
  if (!context.getProgramParameter(p, context.LINK_STATUS)) {
    throw new Error(context.getProgramInfoLog(p) || 'glass shader')
  }
  const uniforms: UniformMap = {}
  for (let i = context.getProgramParameter(p, context.ACTIVE_UNIFORMS); i--; ) {
    const active = context.getActiveUniform(p, i)
    if (!active) continue
    uniforms[active.name] = context.getUniformLocation(p, active.name)
  }
  return { p, u: uniforms }
}

function texture(data?: TexImageSource | null): WebGLTexture {
  if (!gl) throw new Error('glass context unavailable')
  const context = gl
  const t = context.createTexture()
  if (!t) throw new Error('glass texture')
  context.bindTexture(context.TEXTURE_2D, t)
  const parameters: readonly (readonly [number, number])[] = [
    [context.TEXTURE_MIN_FILTER, context.LINEAR],
    [context.TEXTURE_MAG_FILTER, context.LINEAR],
    [context.TEXTURE_WRAP_S, context.CLAMP_TO_EDGE],
    [context.TEXTURE_WRAP_T, context.CLAMP_TO_EDGE],
  ]
  for (const [key, value] of parameters) {
    context.texParameteri(context.TEXTURE_2D, key, value)
  }
  if (data) {
    context.texImage2D(context.TEXTURE_2D, 0, context.RGB, context.RGB, context.UNSIGNED_BYTE, data)
  }
  return t
}

function start(): boolean {
  if (!gl) {
    gl = out.getContext('webgl', { antialias: false })
  }
  if (!gl) return false
  const context = gl
  tx.clear()
  roomWidth = 0
  roomHeight = 0
  try {
    pic = program(PICTURE_SHADER)
    rim = program(RIM_SHADER)
  } catch (error) {
    console.warn(error)
    gl = null
    return false
  }
  const buffer = context.createBuffer()
  if (!buffer) return false
  context.bindBuffer(context.ARRAY_BUFFER, buffer)
  context.bufferData(
    context.ARRAY_BUFFER,
    new Float32Array([0, 0, 1, 0, 0, 1, 1, 1]),
    context.STATIC_DRAW,
  )
  context.enableVertexAttribArray(0)
  context.vertexAttribPointer(0, 2, context.FLOAT, false, 0, 0)
  context.blendFunc(context.ONE, context.ONE_MINUS_SRC_ALPHA)
  fbo = context.createFramebuffer()
  return true
}

out.addEventListener('webglcontextlost', (event) => {
  event.preventDefault()
  gl = null
})
out.addEventListener('webglcontextrestored', () => {
  if (start()) {
    els.forEach((entry) => {
      entry.key = ''
    })
    poke()
  }
})

// pictures are kept small: only a rim a few pixels wide is ever seen of them
function picture(url: string): TextureInfo {
  if (!url) return { w: 0, h: 0 }
  let entry = tx.get(url)
  if (!entry) {
    entry = { w: 0, h: 0 }
    tx.set(url, entry)
    const target = entry
    const image = new Image()
    image.crossOrigin = 'anonymous'
    image.src = url
    small(image, 480)
      .then((canvas) => {
        if (!gl) return
        target.t = texture(canvas)
        target.w = image.naturalWidth
        target.h = image.naturalHeight
        poke()
      })
      .catch(() => undefined)
  }
  return entry
}

function backgroundUrl(value: string): string {
  const match = /^url\((['"]?)(.*)\1\)$/.exec(value.trim())
  return match?.[2] ?? ''
}

// everything on the page a control can float over, back to front, in window pixels
function behind(): GlassSource[] {
  const app = getApp()
  if (!app) return []
  const list: GlassSource[] = []
  const appRect = app.getBoundingClientRect()
  const phone = app.clientWidth <= 700
  const ambient = app.querySelector<HTMLElement>('.amb i.on')
  if (ambient) {
    const url = backgroundUrl(ambient.style.backgroundImage)
    if (url) {
      list.push({
        u: url,
        x: appRect.left - appRect.width * 0.12,
        y: appRect.top - appRect.height * 0.12,
        w: appRect.width * 1.24,
        h: appRect.height * 1.24,
        r: 0,
        o: (Number.parseFloat(ambient.style.getPropertyValue('--ao')) || 0.5) * 0.6,
        f: 0.5,
        z: 1,
        dim: 1,
        fill: true,
      })
    }
  }

  const seen = new Set<Element>()
  const candidates = app.querySelectorAll<HTMLElement>(
    '.hm, [data-glass-source], #page img:not(.lg):not(.lt), #page .code',
  )
  for (const element of candidates) {
    if (element.classList.contains('hm')) {
      if (phone) continue
      const image = element.matches('img')
        ? (element as HTMLImageElement)
        : element.querySelector<HTMLImageElement>('img:not(.lg):not(.lt)')
      if (!image) continue
      const url = image.currentSrc || image.src
      if (!url) continue
      const rect = element.getBoundingClientRect()
      seen.add(element)
      seen.add(image)
      if (!rect.width || rect.bottom < appRect.top || rect.top > appRect.bottom) continue
      list.push({
        u: url,
        x: rect.left,
        y: rect.top,
        w: rect.width,
        h: rect.height,
        r: 0,
        o: 1,
        f: 0.5,
        z: 1.06,
        dim: 0.88,
      })
      continue
    }

    if (element.matches('[data-glass-source]')) {
      if (element.closest('.hm')) continue
      const image = element.matches('img')
        ? (element as HTMLImageElement)
        : element.querySelector<HTMLImageElement>('img')
      if (!image || seen.has(element) || seen.has(image)) continue
      const url = image.currentSrc || image.src
      if (!url) continue
      const rect = element.getBoundingClientRect()
      seen.add(element)
      seen.add(image)
      if (!rect.width || rect.bottom < appRect.top || rect.top > appRect.bottom) continue
      list.push({
        u: url,
        x: rect.left,
        y: rect.top,
        w: rect.width,
        h: rect.height,
        r: 14,
        o: 1,
        f: 0.5,
        z: 1,
        dim: 1,
      })
      continue
    }

    if (element.matches('img')) {
      if (seen.has(element) || (element.closest('.hm') && !phone)) continue
      const rect = element.getBoundingClientRect()
      if (!rect.width || rect.bottom < appRect.top || rect.top > appRect.bottom) continue
      seen.add(element)
      list.push({
        u: element.currentSrc || element.src,
        x: rect.left,
        y: rect.top,
        w: rect.width,
        h: rect.height,
        r: element.closest('.hm') ? 0 : 14,
        o: 1,
        f: 0.5,
        z: 1,
        dim: 1,
      })
      continue
    }

    if (element.classList.contains('code')) {
      if (seen.has(element)) continue
      const rect = element.getBoundingClientRect()
      if (!rect.width || rect.bottom < appRect.top || rect.top > appRect.bottom) continue
      seen.add(element)
      list.push({
        u: '',
        flat: true,
        x: rect.left,
        y: rect.top,
        w: rect.width,
        h: rect.height,
        r: 14,
        o: 1,
        f: 0.5,
        z: 1,
        dim: 1,
      })
    }
  }
  return list
}

function paint(element: HTMLElement, entry: GlassEntry, all: GlassSource[], veiled: boolean): void {
  const app = getApp()
  if (!app || !gl || !pic || !rim) return
  const context = gl
  const bounds = element.getBoundingClientRect()
  const pixelRatio = Math.min(devicePixelRatio, 3)
  const width = bounds.width
  const height = bounds.height
  if (
    !width ||
    bounds.bottom < 0 ||
    bounds.top > innerHeight ||
    element.classList.contains('off')
  ) {
    return
  }
  const dark = document.documentElement.dataset.skin === 'dark' || !!element.closest('.dk')
  const tone = TONE[dark ? 'd' : 'l']
  const pad = entry.amt * 0.4 + 2
  const near = entry.bare
    ? []
    : all.filter(
        (item) =>
          item.x < bounds.right + pad &&
          item.x + item.w > bounds.left - pad &&
          item.y < bounds.bottom + pad &&
          item.y + item.h > bounds.top - pad,
      )
  const veil = veiled && !!element.closest('.top')
  const key = [
    width,
    height,
    dark,
    veil,
    app.classList.contains('onpic'),
    ...near.flatMap((item) => [
      item.u.slice(-12),
      (item.x - bounds.left).toFixed(1),
      (item.y - bounds.top).toFixed(1),
      item.w | 0,
      picture(item.u).w && 1,
    ]),
  ].join()
  if (key === entry.key && entry.c.parentNode === element) return
  entry.key = key

  const W = Math.round(width * pixelRatio)
  const H = Math.round(height * pixelRatio)
  const quality = Math.min(pixelRatio, 2)
  const sw = Math.ceil((width + pad * 2) * quality)
  const sh = Math.ceil((height + pad * 2) * quality)
  const size = [width + pad * 2, height + pad * 2]

  if (out.width < W || out.height < H) {
    out.width = Math.max(out.width, W)
    out.height = Math.max(out.height, H)
  }
  if (roomWidth < sw || roomHeight < sh) {
    roomWidth = Math.max(roomWidth, sw)
    roomHeight = Math.max(roomHeight, sh)
    room = room && context.isTexture(room) ? room : texture()
    context.bindTexture(context.TEXTURE_2D, room)
    context.texImage2D(
      context.TEXTURE_2D,
      0,
      context.RGBA,
      roomWidth,
      roomHeight,
      0,
      context.RGBA,
      context.UNSIGNED_BYTE,
      null,
    )
    if (!fbo) return
    context.bindFramebuffer(context.FRAMEBUFFER, fbo)
    context.framebufferTexture2D(
      context.FRAMEBUFFER,
      context.COLOR_ATTACHMENT0,
      context.TEXTURE_2D,
      room,
      0,
    )
  }
  if (!fbo) return

  const light = document.documentElement.dataset.skin === 'light'
  const bg = light ? [0.95, 0.95, 0.965] : [0.03, 0.03, 0.04]
  context.bindFramebuffer(context.FRAMEBUFFER, fbo)
  context.viewport(0, 0, sw, sh)
  context.clearColor(bg[0] ?? 0.03, bg[1] ?? 0.03, bg[2] ?? 0.04, 1)
  context.clear(context.COLOR_BUFFER_BIT)
  context.enable(context.BLEND)
  context.useProgram(pic.p)
  context.uniform1f(pic.u.up ?? null, 1)
  for (const item of near) {
    const image = item.flat ? null : picture(item.u)
    if (image && !image.t) continue
    let cw = 1
    let ch = 1
    if (image?.t) {
      context.bindTexture(context.TEXTURE_2D, image.t)
      if (!item.fill) {
        const scale = Math.max(item.w / image.w, item.h / image.h) * item.z
        cw = item.w / image.w / scale
        ch = item.h / image.h / scale
      }
    }
    context.uniform4f(
      pic.u.r ?? null,
      (item.x - bounds.left + pad) / (size[0] ?? 1),
      (item.y - bounds.top + pad) / (size[1] ?? 1),
      item.w / (size[0] ?? 1),
      item.h / (size[1] ?? 1),
    )
    context.uniform4f(
      pic.u.c ?? null,
      (1 - cw) * item.f,
      (1 - ch) / 2,
      cw,
      ch,
    )
    context.uniform3f(pic.u.k ?? null, item.w, item.h, item.r)
    context.uniform1f(pic.u.o ?? null, item.o)
    context.uniform1f(pic.u.dim ?? null, item.dim)
    context.uniform4f(
      pic.u.flat_ ?? null,
      0.045,
      0.045,
      0.06,
      item.flat ? 1 : 0,
    )
    context.drawArrays(context.TRIANGLE_STRIP, 0, 4)
  }

  context.bindFramebuffer(context.FRAMEBUFFER, null)
  context.disable(context.BLEND)
  context.viewport(0, out.height - H, W, H)
  context.clearColor(0, 0, 0, 0)
  context.clear(context.COLOR_BUFFER_BIT)
  context.useProgram(rim.p)
  context.bindTexture(context.TEXTURE_2D, room)
  const u = rim.u
  const scale = width / (element.offsetWidth || width)
  context.uniform1f(u.up ?? null, -1)
  context.uniform4f(u.r ?? null, 0, 0, 1, 1)
  context.uniform2f(u.s ?? null, width, height)
  context.uniform2f(u.used ?? null, sw / roomWidth, sh / roomHeight)
  context.uniform1f(u.pad ?? null, pad)
  context.uniform1f(
    u.rad ?? null,
    Math.min(
      Number.parseFloat(getComputedStyle(element).borderTopLeftRadius) * scale || 0,
      width / 2,
      height / 2,
    ),
  )
  context.uniform1f(u.bez ?? null, entry.bez * scale)
  context.uniform1f(u.amt ?? null, entry.amt * scale)
  context.uniform1f(u.px ?? null, pixelRatio)
  context.uniform1f(u.lit ?? null, tone.lit)
  context.uniform1f(u.shade ?? null, tone.shade)
  context.uniform1f(u.bare ?? null, entry.bare ? 1 : 0)
  context.uniform1f(u.press ?? null, tone.press)
  context.uniform3f(u.tone ?? null, tone.tone[0], tone.tone[1], tone.tone[2])
  context.uniform4f(u.tint ?? null, tone.tint[0], tone.tint[1], tone.tint[2], tone.tint[3])
  const veilColor: readonly [number, number, number] =
    light && !dark ? [0.95, 0.95, 0.965] : [0.024, 0.024, 0.035]
  context.uniform4f(
    u.veil ?? null,
    veilColor[0],
    veilColor[1],
    veilColor[2],
    veil ? 0.58 : 0,
  )
  context.uniform2f(u.vy ?? null, bounds.top - app.getBoundingClientRect().top, 104)
  context.drawArrays(context.TRIANGLE_STRIP, 0, 4)

  const canvas = entry.c
  if (canvas.width !== W || canvas.height !== H) {
    canvas.width = W
    canvas.height = H
  } else {
    entry.g.clearRect(0, 0, W, H)
  }
  entry.g.drawImage(out, 0, 0, W, H, 0, 0, W, H)
  if (canvas.parentNode !== element) element.append(canvas)
}

function run(): void {
  raf = 0
  if (!gl || document.hidden) return
  const all = behind()
  const edge = document.querySelector<HTMLElement>('.edge')
  const veiled = edge?.classList.contains('on') ?? false
  els.forEach((entry, element) => {
    if (element.isConnected) {
      paint(element, entry, all, veiled)
    } else {
      entry.observer.disconnect()
      els.delete(element)
    }
  })
  if (performance.now() < until) raf = requestAnimationFrame(run)
}

function poke(ms = 60): void {
  if (!gl) return
  until = Math.max(until, performance.now() + ms)
  raf ||= requestAnimationFrame(run)
}

// bez: width of the bent rim, amt: how far it reaches in, bare: only light, for buttons that sit inside a picture
function add(el: HTMLElement | null, bez: number, amt: number, bare?: boolean): void {
  if (!el || !(el instanceof HTMLElement) || els.has(el)) return
  if (!gl && !document.documentElement.classList.contains('noblur')) start()
  if (!gl) return
  const canvas = document.createElement('canvas')
  canvas.className = 'gx'
  canvas.setAttribute('aria-hidden', 'true')
  const context = canvas.getContext('2d')
  if (!context) return
  const observer = new MutationObserver(() => {
    if (canvas.parentNode !== el) el.append(canvas)
  })
  els.set(el, { bez, amt, bare, c: canvas, g: context, key: '', observer })
  el.append(canvas)
  el.classList.add('wet')
  observer.observe(el, { childList: true })
  poke()
}

function remove(el: HTMLElement | null): void {
  if (!el || !(el instanceof HTMLElement)) return
  const entry = els.get(el)
  if (!entry) return
  entry.observer.disconnect()
  els.delete(el)
  entry.c.remove()
  el.classList.remove('wet')
  poke()
}

if (!document.documentElement.classList.contains('noblur')) start()

export const Glass = { add, poke, remove, out }
