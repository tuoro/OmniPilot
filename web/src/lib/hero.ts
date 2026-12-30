/**
 * 首页大图 WebGL 视差（设计规范 §2.2，算法与参数原样移植自设计稿的 `Hero`）。
 *
 * - 用深度图做视差：鼠标移动时近处动得多、远处动得少；切换影片时按远近依次过渡；
 * - 后端没有深度图，`depth` 传 null 时用 1×1 灰图（82, 82, 82）；
 * - 像素比最高按 1.5 渲染；页面不可见、滚过大图、离开首页时停止渲染；
 * - 画布叠在普通 `<img>` 上，WebGL 不可用时直接看到图片。
 */

interface HeroTextureSet {
  color: WebGLTexture
  depth: WebGLTexture
  focus: number
}

const VERTEX_SHADER =
  'attribute vec2 p;varying vec2 v;void main(){v=p*.5+.5;gl_Position=vec4(p,0.,1.);}'

const FRAGMENT_SHADER = [
  'precision highp float;varying vec2 v;uniform sampler2D A,P,B,Q;uniform float k,ca,za,zb,fa,fb;uniform vec2 m;',
  'vec2 cov(vec2 u,float z,float f){vec2 s=ca>2.?vec2(1.,2./ca):vec2(ca/2.,1.);return (u-.5)*s/z+vec2(s.x*.5+f*(1.-s.x),.5);}',
  'vec3 smp(sampler2D t,sampler2D d,vec2 u,float z,float f){u=cov(u,z,f);vec2 o=u;for(int i=0;i<9;i++){float h=texture2D(d,o).r;o=mix(o,u-m*(h-.32)*.019,.62);}return texture2D(t,o).rgb;}',
  'void main(){vec3 c=smp(B,Q,v,zb,fb);if(k<1.){float d=texture2D(Q,cov(v,zb,fb)).r;float w=smoothstep(0.,1.,clamp(k*2.-(1.-d)*.75-.25*(1.-v.x),0.,1.));c=mix(smp(A,P,v,za,fa),c,w);}gl_FragColor=vec4(c,1.);}',
].join('\n')

const UNIFORM_NAMES = ['k', 'ca', 'za', 'zb', 'fa', 'fb', 'm', 'A', 'P', 'B', 'Q'] as const

function loadImage(url: string): Promise<HTMLImageElement | null> {
  return new Promise((resolve) => {
    const image = new Image()
    image.crossOrigin = 'anonymous'
    image.onload = () => resolve(image)
    image.onerror = () => resolve(null)
    image.src = url
  })
}

export class HeroRenderer {
  private gl: WebGLRenderingContext | null = null
  private canvas: HTMLCanvasElement | null = null
  private uniforms: Record<string, WebGLUniformLocation | null> = {}
  private textures = new Map<string, HeroTextureSet>()
  private pending = new Map<string, Promise<HeroTextureSet>>()
  private a: HeroTextureSet | null = null
  private b: HeroTextureSet | null = null
  private mix = 1
  private m: [number, number] = [0, 0]
  private tgt: [number, number] = [0, 0]
  private raf = 0
  private zoom = 0
  private ok = false
  private active = true
  private calm = false

  /** 挂载画布；会先释放旧的 WebGL 上下文。 */
  mount(canvas: HTMLCanvasElement): void {
    this.destroy()
    this.canvas = canvas
    this.calm =
      typeof window.matchMedia === 'function' &&
      window.matchMedia('(prefers-reduced-motion: reduce)').matches
    const gl = canvas.getContext('webgl', { alpha: false, antialias: false })
    if (!gl) return
    this.gl = gl
    const compile = (type: number, source: string): WebGLShader | null => {
      const shader = gl.createShader(type)
      if (!shader) return null
      gl.shaderSource(shader, source)
      gl.compileShader(shader)
      return shader
    }
    const vertex = compile(gl.VERTEX_SHADER, VERTEX_SHADER)
    const fragment = compile(gl.FRAGMENT_SHADER, FRAGMENT_SHADER)
    if (!vertex || !fragment) return
    const program = gl.createProgram()
    if (!program) return
    gl.attachShader(program, vertex)
    gl.attachShader(program, fragment)
    gl.bindAttribLocation(program, 0, 'p')
    gl.linkProgram(program)
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) return
    gl.useProgram(program)
    gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer())
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW)
    const location = gl.getAttribLocation(program, 'p')
    if (location >= 0) {
      gl.enableVertexAttribArray(location)
      gl.vertexAttribPointer(location, 2, gl.FLOAT, false, 0, 0)
    }
    for (const name of UNIFORM_NAMES) {
      this.uniforms[name] = gl.getUniformLocation(program, name)
    }
    ;['A', 'P', 'B', 'Q'].forEach((name, index) => {
      gl.uniform1i(this.uniforms[name] ?? null, index)
    })
    this.ok = true
  }

  private async makeTexture(
    gl: WebGLRenderingContext,
    url: string | null,
  ): Promise<WebGLTexture> {
    const image = url ? await loadImage(url) : null
    const texture = gl.createTexture()
    if (!texture) throw new Error('无法创建纹理')
    gl.bindTexture(gl.TEXTURE_2D, texture)
    gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, 1)
    if (image && image.width > 0) {
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGB, gl.RGB, gl.UNSIGNED_BYTE, image)
    } else {
      gl.texImage2D(
        gl.TEXTURE_2D,
        0,
        gl.RGB,
        1,
        1,
        0,
        gl.RGB,
        gl.UNSIGNED_BYTE,
        new Uint8Array([82, 82, 82]),
      )
    }
    const params: [number, number][] = [
      [gl.TEXTURE_MIN_FILTER, gl.LINEAR],
      [gl.TEXTURE_MAG_FILTER, gl.LINEAR],
      [gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE],
      [gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE],
    ]
    for (const [name, value] of params) {
      gl.texParameteri(gl.TEXTURE_2D, name, value)
    }
    return texture
  }

  private loadTexture(
    id: string,
    imageUrl: string | null,
    depthUrl: string | null,
    focus: number,
  ): Promise<HeroTextureSet> {
    const cached = this.textures.get(id)
    if (cached) return Promise.resolve(cached)
    const pending = this.pending.get(id)
    if (pending) return pending
    const gl = this.gl
    if (!gl) return Promise.reject(new Error('WebGL 不可用'))
    const task = (async (): Promise<HeroTextureSet> => {
      try {
        const [color, depth] = await Promise.all([
          this.makeTexture(gl, imageUrl),
          this.makeTexture(gl, depthUrl),
        ])
        const set: HeroTextureSet = { color, depth, focus }
        this.textures.set(id, set)
        return set
      } finally {
        this.pending.delete(id)
      }
    })()
    this.pending.set(id, task)
    return task
  }

  /** 切换当前影片；图片未加载完时保持上一张。 */
  async show(
    id: string,
    imageUrl: string | null,
    depthUrl: string | null = null,
    focus = 0.5,
  ): Promise<void> {
    if (!this.ok || !this.gl || !this.canvas) return
    const canvas = this.canvas
    let set: HeroTextureSet
    try {
      set = await this.loadTexture(id, imageUrl, depthUrl, focus)
    } catch {
      return
    }
    if (canvas !== this.canvas || !this.ok) return
    this.a = this.b
    this.b = set
    this.mix = this.a ? 0 : 1
    this.wake()
  }

  /** 预加载下一张，不切换画面。 */
  preload(
    id: string,
    imageUrl: string | null,
    depthUrl: string | null = null,
    focus = 0.5,
  ): void {
    if (!this.ok && !this.gl) return
    void this.loadTexture(id, imageUrl, depthUrl, focus).catch(() => undefined)
  }

  /** 鼠标位置（-1..1），驱动视差。 */
  look(x: number, y: number): void {
    this.tgt = [x, y]
  }

  /** 首页可见且未滚过大图、页面在前台时为 true。 */
  setActive(active: boolean): void {
    if (this.active === active) return
    this.active = active
    if (!active && this.raf) {
      cancelAnimationFrame(this.raf)
      this.raf = 0
    }
    if (active) this.wake()
  }

  wake(): void {
    if (
      !this.ok ||
      !this.b ||
      this.raf ||
      !this.active ||
      !this.canvas?.isConnected ||
      document.hidden
    ) {
      return
    }
    this.raf = requestAnimationFrame(this.draw)
  }

  private draw = (time: number): void => {
    this.raf = 0
    const gl = this.gl
    const canvas = this.canvas
    const b = this.b
    if (!gl || !canvas || !b || !canvas.isConnected) return
    const width = canvas.clientWidth
    const height = canvas.clientHeight
    if (width <= 0 || height <= 0) {
      this.wake()
      return
    }
    const ratio = Math.min(window.devicePixelRatio || 1, 1.5)
    if (
      canvas.width !== Math.round(width * ratio) ||
      canvas.height !== Math.round(height * ratio)
    ) {
      canvas.width = Math.round(width * ratio)
      canvas.height = Math.round(height * ratio)
    }
    gl.viewport(0, 0, canvas.width, canvas.height)
    const drift = this.calm ? 0 : 1
    for (let i = 0; i < 2; i += 1) {
      const target = this.tgt[i] ?? 0
      const current = this.m[i] ?? 0
      const wave = drift * 0.32 * Math.sin(time / (i ? 5200 : 6400) + i)
      this.m[i] = current + (target + wave - current) * 0.055
    }
    this.mix = Math.min(1, this.mix + 1 / (this.calm ? 1 : 62))
    this.zoom += 0.00004
    const eased = this.mix * this.mix * (3 - 2 * this.mix)
    const pairs: [HeroTextureSet, number][] = [
      [this.a ?? b, 0],
      [b, 2],
    ]
    for (const [set, unit] of pairs) {
      gl.activeTexture(gl.TEXTURE0 + unit)
      gl.bindTexture(gl.TEXTURE_2D, set.color)
      gl.activeTexture(gl.TEXTURE1 + unit)
      gl.bindTexture(gl.TEXTURE_2D, set.depth)
    }
    const u = this.uniforms
    gl.uniform1f(u.k ?? null, eased)
    gl.uniform1f(u.ca ?? null, width / height)
    gl.uniform1f(u.fa ?? null, (this.a ?? b).focus)
    gl.uniform1f(u.fb ?? null, b.focus)
    gl.uniform1f(u.za ?? null, 1.055 + eased * 0.03)
    gl.uniform1f(u.zb ?? null, 1.09 - eased * 0.035)
    gl.uniform2f(u.m ?? null, this.m[0], this.m[1])
    gl.drawArrays(gl.TRIANGLES, 0, 3)
    canvas.classList.add('on')
    if (this.active && !document.hidden) {
      this.raf = requestAnimationFrame(this.draw)
    }
  }

  /** 释放画布、纹理和 WebGL 上下文。 */
  destroy(): void {
    if (this.raf) {
      cancelAnimationFrame(this.raf)
      this.raf = 0
    }
    const gl = this.gl
    if (gl) {
      gl.getExtension('WEBGL_lose_context')?.loseContext()
    }
    this.gl = null
    this.canvas = null
    this.uniforms = {}
    this.textures.clear()
    this.pending.clear()
    this.a = null
    this.b = null
    this.mix = 1
    this.m = [0, 0]
    this.tgt = [0, 0]
    this.zoom = 0
    this.ok = false
  }
}
