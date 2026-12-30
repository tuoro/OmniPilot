<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, type Ref } from 'vue'
import AppButton from '../components/AppButton.vue'
import BadgeList from '../components/BadgeList.vue'
import Drawer from '../components/Drawer.vue'
import EpisodeGrid from '../components/EpisodeGrid.vue'
import FilterChip from '../components/FilterChip.vue'
import Fold from '../components/Fold.vue'
import Icon from '../components/Icon.vue'
import { ICON_NAMES } from '../components/Icon.vue'
import IconButton from '../components/IconButton.vue'
import Popover from '../components/Popover.vue'
import PosterCard from '../components/PosterCard.vue'
import ProgressBar from '../components/ProgressBar.vue'
import ProgressRing from '../components/ProgressRing.vue'
import PromoTag from '../components/PromoTag.vue'
import ScoreBar from '../components/ScoreBar.vue'
import ScoreBreakdown from '../components/ScoreBreakdown.vue'
import SegmentedControl from '../components/SegmentedControl.vue'
import Sheet from '../components/Sheet.vue'
import StepperInput from '../components/StepperInput.vue'
import TextField from '../components/TextField.vue'
import ToggleSwitch from '../components/ToggleSwitch.vue'
import WideCard from '../components/WideCard.vue'
import { useTheme } from '../stores/theme'

type ButtonState = 'idle' | 'loading' | 'success' | 'error'
type FilterState = 'off' | 'include' | 'exclude'
type EpisodeState = 'library' | 'downloading' | 'aired' | 'upcoming'
type Tier = 'desktop' | 'tablet' | 'phone' | 'tiny'

interface EpisodeItem {
  number: number
  title: string
  airDate: string
  state: EpisodeState
  progress?: number
}

interface ScorePart {
  label: string
  detail: string
  value: number
}

interface FilterItem {
  label: string
  state: FilterState
}

const {
  theme,
  noblur,
  manualNoblur,
  reducedTransparency,
  backdropSupported,
  setTheme,
  setNoblurSimulation,
} = useTheme()

const themeOptions = [
  { value: 'dark', label: '深色' },
  { value: 'light', label: '浅色' },
]

const themeModel = computed<string>({
  get: () => theme.value,
  set: (value) => {
    if (value === 'light' || value === 'dark') setTheme(value)
  },
})

const noblurModel = computed<boolean>({
  get: () => manualNoblur.value,
  set: (value) => setNoblurSimulation(value),
})

const noblurAuto = computed(() => reducedTransparency.value || !backdropSupported.value)
const noblurStatus = computed(() => {
  if (reducedTransparency.value) return '自动检测：偏好降低透明度'
  if (!backdropSupported.value) return '自动检测：不支持 backdrop-filter'
  return '自动检测：正常'
})

const tier = ref<Tier>('desktop')
let tierObserver: ResizeObserver | null = null

const tierLabel = computed(() => {
  if (tier.value === 'tiny') return '当前：小屏 · ≤ 370px'
  if (tier.value === 'phone') return '当前：手机 · 371–700px'
  if (tier.value === 'tablet') return '当前：平板 · 701–1080px'
  return '当前：电脑 · > 1080px'
})

function measureTier(): void {
  const app = document.querySelector<HTMLElement>('.app')
  if (!app) return
  const width = app.clientWidth
  tier.value = width <= 370 ? 'tiny' : width <= 700 ? 'phone' : width <= 1080 ? 'tablet' : 'desktop'
}

const timers = new Set<number>()

function schedule(task: () => void, delay: number): void {
  const id = window.setTimeout(() => {
    timers.delete(id)
    task()
  }, delay)
  timers.add(id)
}

const pushOkState = ref<ButtonState>('idle')
const pushFailState = ref<ButtonState>('idle')
const iconClicks = ref(0)

function runState(target: Ref<ButtonState>, result: 'success' | 'error'): void {
  if (target.value !== 'idle') return
  target.value = 'loading'
  schedule(() => {
    target.value = result
    schedule(
      () => {
        if (target.value === result) target.value = 'idle'
      },
      result === 'error' ? 2000 : 1500,
    )
  }, 850)
}

function runPushOk(): void {
  runState(pushOkState, 'success')
}

function runPushFail(): void {
  runState(pushFailState, 'error')
}

const segmentValue = ref('score')
const segmentOptions = [
  { value: 'score', label: '评分' },
  { value: 'size', label: '体积' },
  { value: 'seed', label: '做种' },
  { value: 'time', label: '发布时间' },
]
const segmentLabel = computed(
  () => segmentOptions.find((option) => option.value === segmentValue.value)?.label ?? '评分',
)

const autoScan = ref(true)
const freeOnly = ref(false)

const triFilters = ref<FilterItem[]>([
  { label: '分辨率', state: 'include' },
  { label: '片源', state: 'exclude' },
  { label: 'HDR', state: 'off' },
  { label: '音轨', state: 'off' },
  { label: '中字', state: 'include' },
])

const twoFilters = ref<FilterItem[]>([
  { label: '4K', state: 'include' },
  { label: 'REMUX', state: 'off' },
  { label: '杜比视界', state: 'off' },
  { label: '免费', state: 'include' },
  { label: 'H&R', state: 'off' },
])

const filterSummary = computed(() => {
  const all = [...triFilters.value, ...twoFilters.value]
  const include = all.filter((item) => item.state === 'include').length
  const exclude = triFilters.value.filter((item) => item.state === 'exclude').length
  return `只要 ${include} 项 · 不要 ${exclude} 项`
})

const weight = ref(400)
const siteName = ref('')
const seeders = ref('128')
const weightField = ref('400')

const compactError = computed(() => {
  const value = seeders.value.trim()
  if (value === '') return ''
  return /^\d+$/.test(value) ? '' : '请输入不小于 0 的整数'
})

const foldOpen = ref(false)

const badgeLabels = ['ATMOS', '4K', 'DOLBY VISION', 'REMUX']
const badgeLabels2 = ['中字', 'WEB-DL', 'HDR10+', '1080P']

const promos = [
  { label: '2×FREE', caption: 'download 0 · upload 2', downloadFactor: 0, uploadFactor: 2 },
  { label: 'FREE', caption: 'download 0 · upload 1', downloadFactor: 0, uploadFactor: 1 },
  { label: '50%', caption: 'download 0.5', downloadFactor: 0.5, uploadFactor: 1 },
  { label: '30%', caption: 'download 0.3', downloadFactor: 0.3, uploadFactor: 1 },
  { label: '无促销', caption: 'download 1', downloadFactor: 1, uploadFactor: 1 },
]

const progress = ref(64)
const scanning = ref(false)

function triggerScan(): void {
  scanning.value = false
  schedule(() => {
    scanning.value = true
    schedule(() => {
      scanning.value = false
    }, 1250)
  }, 40)
}

const episodes: EpisodeItem[] = [
  { number: 1, title: '示例一', airDate: '2026-11-06', state: 'library' },
  { number: 2, title: '示例二', airDate: '2026-11-13', state: 'library' },
  { number: 3, title: '示例三', airDate: '2026-11-20', state: 'library' },
  { number: 4, title: '示例四', airDate: '2026-11-27', state: 'downloading', progress: 64 },
  { number: 5, title: '示例五', airDate: '2026-12-04', state: 'aired' },
  { number: 6, title: '示例六', airDate: '2026-12-11', state: 'upcoming' },
  { number: 7, title: '示例七', airDate: '2026-12-18', state: 'upcoming' },
  { number: 8, title: '示例八', airDate: '2026-12-25', state: 'upcoming' },
  { number: 9, title: '示例九', airDate: '2027-01-01', state: 'upcoming' },
  { number: 10, title: '示例十', airDate: '2027-01-08', state: 'upcoming' },
]

const scoreParts: ScorePart[] = [
  { label: '分辨率', detail: '4K', value: 400 },
  { label: '片源', detail: 'REMUX', value: 500 },
  { label: 'HDR', detail: '杜比视界', value: 150 },
  { label: '音轨', detail: 'ATMOS', value: 100 },
  { label: '中字', detail: '中文字幕', value: 100 },
  { label: '促销', detail: '2×FREE', value: 500 },
  { label: '做种', detail: '187 人做种', value: 400 },
  { label: '站点优先级', detail: '第 1 档', value: 100 },
  { label: 'H&R', detail: '有 H&R 考核', value: -200 },
  { label: '自定义加减分', detail: '屏蔽低码率', value: -200 },
]

const NEUTRAL_POSTER = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(
  '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 400 600"><defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#3b3b45"/><stop offset="0.55" stop-color="#25252d"/><stop offset="1" stop-color="#15151a"/></linearGradient></defs><rect width="400" height="600" fill="url(#g)"/><g fill="none" stroke="rgba(255,255,255,0.14)" stroke-width="1.5"><circle cx="200" cy="280" r="92"/><path d="M0 480h400M0 120h400M200 188v184"/></g><text x="200" y="560" text-anchor="middle" fill="rgba(255,255,255,0.4)" font-family="sans-serif" font-size="18">NEUTRAL TEST CARD</text></svg>',
)}`

const NEUTRAL_WIDE = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(
  '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 640 360"><defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#3d3d47"/><stop offset="0.55" stop-color="#25252d"/><stop offset="1" stop-color="#16161b"/></linearGradient></defs><rect width="640" height="360" fill="url(#g)"/><g fill="none" stroke="rgba(255,255,255,0.14)" stroke-width="1.5"><circle cx="320" cy="170" r="82"/><path d="M0 270h640M0 90h640M320 88v164"/></g><text x="320" y="338" text-anchor="middle" fill="rgba(255,255,255,0.4)" font-family="sans-serif" font-size="16">NEUTRAL TEST CARD</text></svg>',
)}`

const popOpen = ref(false)
const popoverAnchor = ref<HTMLElement | null>(null)
const popChoice = ref('按评分排序')

function togglePopover(): void {
  if (!popOpen.value) {
    sheetOpen.value = false
    drawerOpen.value = false
  }
  popOpen.value = !popOpen.value
}

function choosePop(label: string): void {
  popChoice.value = label
  popOpen.value = false
}

const sheetOpen = ref(false)
const sheetNote = ref('')
const sheetFree = ref(true)

function openSheet(): void {
  popOpen.value = false
  drawerOpen.value = false
  sheetOpen.value = true
}

const drawerOpen = ref(false)

function openDrawer(): void {
  popOpen.value = false
  sheetOpen.value = false
  drawerOpen.value = true
}

const fontSizes = [
  { token: '--fs11', px: 11 },
  { token: '--fs13', px: 13 },
  { token: '--fs14', px: 14 },
  { token: '--fs16', px: 16 },
  { token: '--fs18', px: 18 },
  { token: '--fs22', px: 22 },
  { token: '--fs26', px: 26 },
  { token: '--fs34', px: 34 },
  { token: '--fs40', px: 40 },
  { token: '--fs46', px: 46 },
]

const fontWeights = [
  { value: 430, label: '430 · 正文' },
  { value: 500, label: '500 · 标签' },
  { value: 590, label: '590 · 标题' },
  { value: 560, label: '560 · 展示' },
]

onMounted(() => {
  measureTier()
  const app = document.querySelector<HTMLElement>('.app')
  if (app) {
    tierObserver = new ResizeObserver(measureTier)
    tierObserver.observe(app)
  }
})

onBeforeUnmount(() => {
  timers.forEach((id) => window.clearTimeout(id))
  timers.clear()
  tierObserver?.disconnect()
  tierObserver = null
})
</script>

<template>
  <div class="dev-page">
    <header class="dev-hero">
      <div class="dev-hero-copy">
        <p class="dev-kicker mono">OMNIPILOT · DEV ONLY</p>
        <h1>控件总览</h1>
        <p class="dev-lead">
          设计令牌、字体、图标与基础控件的开发模式验收页。所有控件都使用正式令牌与动效参数；生产构建不包含本页面。
        </p>
      </div>

      <div class="dev-toolbar">
        <div class="toolbar-row toolbar-row--stack">
          <span class="toolbar-label">主题</span>
          <SegmentedControl v-model="themeModel" :options="themeOptions" :ariaLabel="'主题切换'" />
        </div>
        <div class="toolbar-row">
          <div>
            <div class="toolbar-label">模拟 noblur</div>
            <div class="toolbar-status">{{ noblurStatus }} · 当前 .noblur：{{ noblur ? '开' : '关' }}</div>
          </div>
          <ToggleSwitch v-model="noblurModel" :ariaLabel="'模拟降低透明度'" />
        </div>
        <div class="toolbar-row toolbar-row--stack">
          <div>
            <div class="toolbar-label">容器断点</div>
            <div class="toolbar-status">phone / tablet / tiny 为上限命中，可叠加</div>
          </div>
          <div class="bp-chips" aria-live="polite">
            <span class="bp-chip bp-chip--active inline-flex">{{ tierLabel }}</span>
            <span class="bp-chip hidden tablet:inline-flex">tablet ≤ 1080</span>
            <span class="bp-chip hidden phone:inline-flex">phone ≤ 700</span>
            <span class="bp-chip hidden tiny:inline-flex">tiny ≤ 370</span>
          </div>
        </div>
        <p v-if="noblurAuto" class="toolbar-status">
          自动兜底已生效，手动开关不会关闭实底玻璃。
        </p>
      </div>
    </header>

    <section class="dev-section" aria-labelledby="type-heading">
      <div class="dev-section-head">
        <span class="dev-section-index">01</span>
        <h2 id="type-heading">字体与字号</h2>
      </div>
      <p class="dev-section-desc">
        中文思源黑体可变字体，西文与数字使用定制 Omni Latin，等宽使用 IBM Plex Mono 500。十档字号、四档字重、等宽数字与代码体。
      </p>

      <div class="type-stack">
        <div v-for="item in fontSizes" :key="item.token" class="type-row">
          <span class="type-token">{{ item.token }} · {{ item.px }}px</span>
          <span class="type-sample" :style="{ fontSize: `${item.px}px` }">收藏有序，播放从容</span>
        </div>
      </div>

      <div class="weight-grid">
        <div v-for="weightItem in fontWeights" :key="weightItem.value" class="weight-item">
          <span class="type-token">{{ weightItem.label }}</span>
          <p class="weight-sample" :style="{ fontWeight: weightItem.value }">OmniPilot 让收藏有秩序</p>
        </div>
      </div>

      <div class="type-meta">
        <div class="type-meta-box">
          <div class="demo-label">.num 等宽数字</div>
          <div class="num-demo num">
            <span>0123456789</span>
            <span>1,234,567</span>
            <span>−200</span>
            <span>76.4%</span>
          </div>
        </div>
        <div class="type-meta-box">
          <div class="demo-label">--mono 代码体</div>
          <code class="dev-code mono">promoFromFactors(0, 2) → "2×FREE"</code>
        </div>
      </div>
    </section>

    <section class="dev-section" aria-labelledby="icons-heading">
      <div class="dev-section-head">
        <span class="dev-section-index">02</span>
        <h2 id="icons-heading">全套图标</h2>
      </div>
      <p class="dev-section-desc">
        {{ ICON_NAMES.length }} 个 24×24 自定义 SVG 图标，描边 1.7，圆头圆角，1em 随字号变化，全部 aria-hidden。
      </p>
      <div class="icon-grid">
        <div v-for="iconName in ICON_NAMES" :key="iconName" class="icon-cell">
          <Icon :name="iconName" />
          <span>{{ iconName }}</span>
        </div>
      </div>
    </section>

    <section class="dev-section" aria-labelledby="buttons-heading">
      <div class="dev-section-head">
        <span class="dev-section-index">03</span>
        <h2 id="buttons-heading">按钮与图标按钮</h2>
      </div>
      <p class="dev-section-desc">五种变体、五种尺寸，按下缩放与玻璃放大，loading 时禁用防连点，成功与失败状态内联展示。</p>

      <div class="demo-grid grid grid-cols-2 gap-x-11 gap-y-7 tablet:grid-cols-1">
        <div class="demo-block">
          <div class="demo-label">五种变体</div>
          <div class="demo-row">
            <AppButton label="主要操作" variant="pri" icon="plus" />
            <AppButton label="次要操作" variant="sec" />
            <span class="demo-glass">
              <AppButton label="玻璃按钮" variant="glass" icon="theme" />
            </span>
            <AppButton label="危险操作" variant="dng" icon="x" />
            <AppButton label="已完成" variant="done" icon="check" />
          </div>
        </div>

        <div class="demo-block">
          <div class="demo-label">五种尺寸</div>
          <div class="demo-row demo-row--align-end">
            <AppButton label="Hero" variant="pri" size="hero" />
            <AppButton label="标题栏" variant="sec" size="header" />
            <AppButton label="默认" variant="sec" />
            <AppButton label="小号" variant="sec" size="sm" />
            <AppButton label="极小" variant="sec" size="xs" />
          </div>
        </div>

        <div class="demo-block demo-block--wide col-span-2 tablet:col-span-1">
          <div class="demo-label">内联状态 · 点击触发</div>
          <div class="demo-row">
            <AppButton
              label="推送（成功）"
              variant="pri"
              icon="get"
              :state="pushOkState"
              loading-text="推送中"
              success-text="已推送"
              @click="runPushOk"
            />
            <AppButton
              label="推送（失败）"
              variant="sec"
              :state="pushFailState"
              loading-text="推送中"
              error-text="推送失败"
              @click="runPushFail"
            />
            <AppButton label="禁用态" variant="sec" disabled />
          </div>
          <p class="demo-note">loading 期间按钮不可点击；成功约 1.5 秒、失败约 2 秒后回到 idle。</p>
        </div>

        <div class="demo-block">
          <div class="demo-label">图标按钮 · 36×36</div>
          <div class="demo-row">
            <IconButton icon="more" :ariaLabel="'更多'" @click="iconClicks++" />
            <IconButton icon="bell" :ariaLabel="'通知'" @click="iconClicks++" />
            <IconButton icon="theme" :ariaLabel="'主题'" @click="iconClicks++" />
            <IconButton icon="copy" :ariaLabel="'复制'" @click="iconClicks++" />
            <span class="demo-glass">
              <IconButton icon="play" :ariaLabel="'播放'" glass @click="iconClicks++" />
            </span>
          </div>
          <p class="demo-note">已触发 {{ iconClicks }} 次</p>
        </div>
      </div>
    </section>

    <section class="dev-section" aria-labelledby="controls-heading">
      <div class="dev-section-head">
        <span class="dev-section-index">04</span>
        <h2 id="controls-heading">输入与选择</h2>
      </div>
      <p class="dev-section-desc">分段控件、开关、筛选标签、加减输入、文本输入与折叠面板；手机输入框字号不低于 16px，避免 iOS 自动缩放。</p>

      <div class="demo-grid grid grid-cols-2 gap-x-11 gap-y-7 tablet:grid-cols-1">
        <div class="demo-block">
          <div class="demo-label">分段控件 · 弹簧滑块</div>
          <SegmentedControl v-model="segmentValue" :options="segmentOptions" :ariaLabel="'排序方式'" />
          <p class="demo-note">当前排序：{{ segmentLabel }}</p>
        </div>

        <div class="demo-block">
          <div class="demo-label">开关</div>
          <div class="demo-stack">
            <div class="demo-switch-row">
              <span>自动巡检</span>
              <ToggleSwitch v-model="autoScan" :ariaLabel="'自动巡检'" />
              <span class="text-t2">{{ autoScan ? '开' : '关' }}</span>
            </div>
            <div class="demo-switch-row">
              <span>只要免费</span>
              <ToggleSwitch v-model="freeOnly" :ariaLabel="'只要免费'" />
              <span class="text-t2">{{ freeOnly ? '开' : '关' }}</span>
            </div>
          </div>
          <p class="demo-note">按住开关，24px 滑块会拉宽到 28px。</p>
        </div>

        <div class="demo-block demo-block--wide col-span-2 tablet:col-span-1">
          <div class="demo-label">筛选标签 · 三态（未选 → 只要 → 不要）</div>
          <div class="demo-row">
            <FilterChip
              v-for="filter in triFilters"
              :key="filter.label"
              v-model="filter.state"
              :label="filter.label"
              tri-state
            />
          </div>
          <div class="demo-label demo-label--sub">两态（未选 → 只要）</div>
          <div class="demo-row">
            <FilterChip
              v-for="filter in twoFilters"
              :key="filter.label"
              v-model="filter.state"
              :label="filter.label"
            />
          </div>
          <p class="demo-note">{{ filterSummary }}。不要态使用 14% 红色底与叉图标。</p>
        </div>

        <div class="demo-block">
          <div class="demo-label">加减输入 · step 50</div>
          <div class="demo-step-row">
            <span>4K 权重</span>
            <StepperInput
              v-model="weight"
              :step="50"
              :min="-5000"
              :max="5000"
              :default-value="400"
              :ariaLabel="'4K 权重'"
            />
            <AppButton
              label="恢复默认"
              variant="sec"
              size="xs"
              :disabled="weight === 400"
              @click="weight = 400"
            />
          </div>
          <p class="demo-note">改动后左侧出现「默认 400」，数字加粗。</p>
        </div>

        <div class="demo-block demo-block--wide col-span-2 tablet:col-span-1">
          <div class="demo-label">输入框</div>
          <div class="demo-field-grid grid grid-cols-[minmax(0,1.3fr)_minmax(0,1fr)_auto] items-start gap-4 phone:grid-cols-1">
            <TextField
              v-model="siteName"
              label="站点名称"
              prefix="https://"
              placeholder="example.org"
            />
            <TextField
              v-model="seeders"
              label="最少做种"
              size="compact"
              suffix="人"
              :error="compactError"
            />
            <TextField
              v-model="weightField"
              label="权重"
              size="number"
              input-mode="numeric"
            />
          </div>
          <p class="demo-note">紧凑输入在手机上高度 40、字号 16；数字输入 72×32（手机高 40）。</p>
        </div>

        <div class="demo-block">
          <div class="demo-label">折叠面板</div>
          <div class="demo-row">
            <AppButton
              :label="foldOpen ? '收起说明' : '展开说明'"
              variant="sec"
              size="sm"
              :icon="foldOpen ? 'up' : 'down'"
              @click="foldOpen = !foldOpen"
            />
          </div>
          <Fold :open="foldOpen">
            <div class="fold-demo">
              评分依据、权重说明和规则备注都可以放在这里。折叠使用 grid-template-rows 0fr → 1fr 弹簧过渡，内层透明度 180ms。
            </div>
          </Fold>
        </div>
      </div>
    </section>

    <section class="dev-section" aria-labelledby="feedback-heading">
      <div class="dev-section-head">
        <span class="dev-section-index">05</span>
        <h2 id="feedback-heading">徽章、进度与剧集</h2>
      </div>
      <p class="dev-section-desc">画质徽章按固定顺序渲染，促销标签映射后端倍率，进度与剧集方格覆盖全部状态。</p>

      <div class="demo-grid grid grid-cols-2 gap-x-11 gap-y-7 tablet:grid-cols-1">
        <div class="demo-block">
          <div class="demo-label">画质徽章 · 固定顺序</div>
          <div class="demo-row">
            <BadgeList :labels="badgeLabels" />
          </div>
          <div class="demo-row demo-row--mt">
            <BadgeList :labels="badgeLabels2" />
          </div>
          <p class="demo-note">输入顺序打乱后仍按分辨率、片源、HDR、音轨、中字渲染；仅 4K 实底反色。</p>
        </div>

        <div class="demo-block">
          <div class="demo-label">促销标签</div>
          <div class="promo-list">
            <div v-for="promo in promos" :key="promo.label" class="promo-item">
              <PromoTag
                :download-factor="promo.downloadFactor"
                :upload-factor="promo.uploadFactor"
              />
              <span class="mono">{{ promo.caption }}</span>
            </div>
          </div>
        </div>

        <div class="demo-block">
          <div class="demo-label">进度条与环形进度</div>
          <div class="progress-demo">
            <ProgressRing :value="progress" label="下载进度" />
            <div class="progress-demo-body">
              <ProgressBar :value="progress" :ariaLabel="'下载进度'" />
              <div class="t2 num">{{ progress }}%</div>
            </div>
          </div>
          <div class="demo-row demo-row--mt">
            <AppButton
              v-for="value in [24, 64, 92]"
              :key="value"
              :label="`${value}%`"
              size="xs"
              :variant="progress === value ? 'pri' : 'sec'"
              @click="progress = value"
            />
          </div>
        </div>

        <div class="demo-block demo-block--wide col-span-2 tablet:col-span-1">
          <div class="demo-label">剧集方格 · 4 态与巡检</div>
          <EpisodeGrid :episodes="episodes" :scanning="scanning" />
          <div class="demo-row demo-row--mt">
            <AppButton label="触发巡检动画" size="sm" icon="scan" @click="triggerScan" />
            <span class="demo-note">已入库 / 下载中 / 已播未入库 / 未播出，悬停可看完整日期与状态。</span>
          </div>
        </div>
      </div>
    </section>

    <section class="dev-section" aria-labelledby="score-heading">
      <div class="dev-section-head">
        <span class="dev-section-index">06</span>
        <h2 id="score-heading">评分</h2>
      </div>
      <p class="dev-section-desc">评分条展示数值与可选「最佳」标签；评分明细含正负分、斜条纹与悬停联动高亮。</p>

      <div class="demo-grid grid grid-cols-2 gap-x-11 gap-y-7 tablet:grid-cols-1">
        <div class="demo-block">
          <div class="demo-label">评分条</div>
          <div class="demo-score-row">
            <ScoreBar :score="1850" :max="2250" best />
            <ScoreBar :score="1490" :max="2250" />
          </div>
          <p class="demo-note">进度条宽 58px，手机 46px；负分统一使用 U+2212。</p>
        </div>

        <div class="demo-block demo-block--wide col-span-2 tablet:col-span-1">
          <div class="demo-label">评分明细 · 悬停或聚焦联动</div>
          <ScoreBreakdown :parts="scoreParts" :total="1850" :max="2250" by="Balanced 4K" />
        </div>
      </div>
    </section>

    <section class="dev-section" aria-labelledby="cards-heading">
      <div class="dev-section-head">
        <span class="dev-section-index">07</span>
        <h2 id="cards-heading">卡片</h2>
      </div>
      <p class="dev-section-desc">无图时使用 --fill 底与 film 图标；中性测试图只用于验证加载、裁切与暂停态，不是影片海报。</p>

      <div class="demo-grid grid grid-cols-2 gap-x-11 gap-y-7 tablet:grid-cols-1">
        <div class="demo-block demo-block--wide col-span-2 tablet:col-span-1">
          <div class="demo-label">海报卡 · 2:3 / 方形 1:1</div>
          <div class="poster-demo grid grid-cols-4 gap-4 phone:grid-cols-2">
            <PosterCard title="无图占位" subtitle="film 图标 · 2:3" />
            <PosterCard
              title="中性测试图"
              subtitle="非影片海报"
              :src="NEUTRAL_POSTER"
              alt="中性渐变测试卡"
            />
            <PosterCard title="无图占位 02" subtitle="悬停 3D 倾斜" />
            <PosterCard title="方形封面" subtitle="1:1 · 圆角 12" square />
          </div>
          <p class="demo-note">悬停海报可看到 1.045 放大、±6.5° / ±5° 倾斜与高光跟随。</p>
        </div>

        <div class="demo-block demo-block--wide col-span-2 tablet:col-span-1">
          <div class="demo-label">横卡 · 16:9 / 暂停态</div>
          <div class="wide-demo grid grid-cols-2 gap-6 tablet:grid-cols-1">
            <WideCard
              title="无图占位横卡"
              subtitle="16:9 · 底部剧集进度条"
              :episodes="[
                { state: 'have' },
                { state: 'have' },
                { state: 'have' },
                { state: 'downloading', progress: 64 },
                { state: 'pending' },
                { state: 'pending' },
                { state: 'pending' },
                { state: 'pending' },
              ]"
            />
            <WideCard
              title="暂停态测试卡"
              subtitle="饱和度 25% · 亮度 72%"
              :src="NEUTRAL_WIDE"
              alt="中性横版渐变测试卡"
              paused
              :episodes="[
                { state: 'have' },
                { state: 'have' },
                { state: 'downloading', progress: 38 },
                { state: 'pending' },
                { state: 'pending' },
                { state: 'pending' },
              ]"
            />
          </div>
          <p class="demo-note">悬停放大 1.025；暂停态降低饱和度与亮度。</p>
        </div>
      </div>
    </section>

    <section class="dev-section" aria-labelledby="overlays-heading">
      <div class="dev-section-head">
        <span class="dev-section-index">08</span>
        <h2 id="overlays-heading">浮层</h2>
      </div>
      <p class="dev-section-desc">Popover、Sheet 与 Drawer 都可实际打开；Esc、点击外部或遮罩关闭，Sheet 与 Drawer 打开时主内容进入 inert。</p>

      <div class="demo-grid grid grid-cols-2 gap-x-11 gap-y-7 tablet:grid-cols-1">
        <div class="demo-block demo-block--wide col-span-2 tablet:col-span-1">
          <div class="demo-label">Popover · 从触发位置弹出</div>
          <div class="demo-row">
            <span ref="popoverAnchor" class="inline-flex">
              <AppButton
                label="排序与筛选"
                variant="sec"
                icon="filter"
                @click="togglePopover"
              />
            </span>
            <span class="demo-note">当前选择：{{ popChoice }}</span>
          </div>
        </div>

        <div class="demo-block">
          <div class="demo-label">Sheet · 电脑居中 / 手机底部</div>
          <div class="demo-row">
            <AppButton label="打开 Sheet" variant="pri" icon="up" @click="openSheet" />
          </div>
          <p class="demo-note">电脑 32px 圆角放大淡入；手机底部 42px 圆角并显示拉条。</p>
        </div>

        <div class="demo-block">
          <div class="demo-label">Drawer · 电脑右侧 / 手机底部</div>
          <div class="demo-row">
            <AppButton label="打开 Drawer" variant="sec" icon="right" @click="openDrawer" />
          </div>
          <p class="demo-note">电脑右侧滑入，最宽 560px、34px 圆角；手机升起 92% 高、顶部 38px 圆角。</p>
        </div>
      </div>
    </section>

    <footer class="dev-footer">
      <span>OmniPilot 前端基础层 · 第 1 步验收</span>
      <span class="mono">DEV ONLY · /__dev/controls</span>
    </footer>

    <Popover
      v-model:open="popOpen"
      :anchor="popoverAnchor"
      :ariaLabel="'排序与筛选'"
      :width="320"
    >
      <button
        class="pop-item"
        type="button"
        role="menuitem"
        @click="choosePop('按评分排序')"
      >
        <span>按评分排序</span>
        <Icon v-if="popChoice === '按评分排序'" name="check" />
      </button>
      <button
        class="pop-item"
        type="button"
        role="menuitem"
        @click="choosePop('按体积排序')"
      >
        <span>按体积排序</span>
        <Icon v-if="popChoice === '按体积排序'" name="check" />
      </button>
      <button
        class="pop-item"
        type="button"
        role="menuitem"
        @click="choosePop('按做种排序')"
      >
        <span>按做种排序</span>
        <Icon v-if="popChoice === '按做种排序'" name="check" />
      </button>
      <hr />
      <button
        class="pop-item two-line"
        type="button"
        role="menuitem"
        @click="choosePop('仅看免费种子')"
      >
        <span>
          仅看免费种子
          <small>只保留 FREE 与 2×FREE，排除付费种子</small>
        </span>
        <Icon v-if="popChoice === '仅看免费种子'" name="check" />
      </button>
      <hr />
      <p class="t3">Esc 或点击外部关闭</p>
    </Popover>

    <Sheet v-model:open="sheetOpen" :ariaLabel="'筛选演示弹层'">
      <h3>筛选演示</h3>
      <p class="d0">
        电脑居中放大淡入，手机底部升起。打开时主内容被设为 inert，Esc 或点击遮罩关闭。
      </p>
      <TextField v-model="sheetNote" label="备注" placeholder="输入内容试试焦点与滚动" />
      <div class="sheet-row">
        <span>只看免费</span>
        <ToggleSwitch v-model="sheetFree" :ariaLabel="'只看免费'" />
      </div>
      <template #footer>
        <span class="t3">Esc 关闭</span>
        <AppButton label="取消" variant="sec" size="sm" @click="sheetOpen = false" />
        <AppButton label="应用筛选" variant="pri" size="sm" @click="sheetOpen = false" />
      </template>
    </Sheet>

    <Drawer v-model:open="drawerOpen" :ariaLabel="'详情抽屉演示'">
      <div class="drawer-demo">
        <div class="drawer-head">
          <div class="drawer-poster" aria-hidden="true">
            <Icon name="film" />
          </div>
          <div>
            <span class="drawer-kicker">DRAWER DEMO</span>
            <h3>详情抽屉</h3>
            <p>
              电脑右侧滑入，最宽 560px；手机底部升起，高 92%。打开时主内容被设为 inert，Esc 或点击遮罩关闭。
            </p>
            <div class="drawer-badges">
              <BadgeList :labels="['ATMOS', '4K', 'REMUX']" />
            </div>
          </div>
        </div>
        <div class="drawer-section">
          <div class="demo-label">下载进度</div>
          <ProgressBar :value="76.4" :ariaLabel="'下载进度'" />
        </div>
        <div class="drawer-section">
          <div class="demo-label">剧集状态</div>
          <EpisodeGrid :episodes="episodes" />
        </div>
        <div class="drawer-section">
          <AppButton label="关闭抽屉" variant="pri" @click="drawerOpen = false" />
        </div>
      </div>
    </Drawer>
  </div>
</template>

<style scoped>
.dev-page {
  width: 100%;
  max-width: 1560px;
  min-width: 0;
  margin: 0 auto;
  padding: calc(var(--sat) + 118px) var(--px) 150px;
  color: var(--t1);
}

.dev-hero {
  display: grid;
  grid-template-columns: minmax(0, 1fr) minmax(0, 460px);
  gap: 32px 48px;
  align-items: end;
  padding-bottom: 32px;
  border-bottom: 1px solid var(--line);
}

.dev-hero-copy {
  min-width: 0;
}

.dev-kicker {
  margin-bottom: 12px;
  color: var(--t3);
  font-size: var(--fs11);
  letter-spacing: 0.14em;
}

.dev-hero h1 {
  margin-bottom: 14px;
  font-size: var(--fs46);
  font-weight: var(--wd);
  line-height: 1.05;
  letter-spacing: -0.02em;
}

.dev-lead {
  max-width: 62ch;
  color: var(--t2);
  font-size: var(--fs16);
  line-height: 1.65;
}

.dev-toolbar {
  display: flex;
  flex-direction: column;
  gap: 14px;
  min-width: 0;
  padding: 18px;
  border: 1px solid var(--line);
  border-radius: 24px;
  background: var(--fill);
}

.toolbar-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px 16px;
  min-width: 0;
}

.toolbar-label {
  color: var(--t2);
  font-size: var(--fs13);
  white-space: nowrap;
}

.toolbar-status {
  margin-top: 3px;
  color: var(--t3);
  font-size: var(--fs13);
  line-height: 1.5;
}

.bp-chips {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  align-items: center;
  min-width: 0;
}

.bp-chip {
  align-items: center;
  height: 26px;
  padding: 0 9px;
  border-radius: 13px;
  color: var(--t2);
  box-shadow: inset 0 0 0 1px var(--line);
  font-size: var(--fs11);
  font-weight: var(--w2);
  white-space: nowrap;
}

.bp-chip--active {
  background: var(--solid);
  color: var(--inv);
  box-shadow: none;
  font-weight: var(--w3);
}

.dev-section {
  margin-top: 52px;
}

.dev-section-head {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  gap: 8px 14px;
  padding-top: 18px;
  border-top: 1px solid var(--line);
}

.dev-section-index {
  color: var(--t3);
  font-family: var(--mono);
  font-size: var(--fs11);
  letter-spacing: 0.08em;
}

.dev-section-head h2 {
  font-size: var(--fs26);
  font-weight: var(--w3);
  line-height: 1.2;
}

.dev-section-desc {
  max-width: 76ch;
  margin-top: 16px;
  color: var(--t2);
  font-size: var(--fs14);
  line-height: 1.65;
}

.demo-grid {
  margin-top: 22px;
}

.demo-block {
  min-width: 0;
  padding-top: 14px;
  border-top: 1px solid var(--line);
}

.demo-label {
  margin-bottom: 12px;
  color: var(--t3);
  font-size: var(--fs13);
  letter-spacing: 0.02em;
}

.demo-label--sub {
  margin-top: 16px;
}

.demo-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 10px;
  min-width: 0;
}

.demo-row--mt {
  margin-top: 14px;
}

.demo-row--align-end {
  align-items: flex-end;
}

.demo-note {
  margin-top: 10px;
  color: var(--t3);
  font-size: var(--fs13);
  line-height: 1.6;
}

.demo-row .demo-note {
  margin-top: 0;
}

.demo-glass {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  padding: 10px;
  border-radius: 20px;
  background: linear-gradient(
    135deg,
    color-mix(in srgb, var(--t1) 18%, transparent),
    color-mix(in srgb, var(--t1) 6%, transparent) 55%,
    color-mix(in srgb, var(--t1) 12%, transparent)
  );
  box-shadow: inset 0 0 0 1px var(--line);
}

.demo-stack {
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.demo-switch-row {
  display: flex;
  align-items: center;
  gap: 12px;
  font-size: var(--fs14);
}

.demo-step-row {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 12px;
  font-size: var(--fs14);
}

.demo-step-row > span:first-child {
  min-width: 64px;
  color: var(--t2);
}

.fold-demo {
  margin-top: 12px;
  padding: 14px 16px;
  border-radius: 16px;
  background: var(--fill);
  color: var(--t2);
  font-size: var(--fs14);
  line-height: 1.7;
}

.type-stack {
  margin-top: 22px;
}

.type-row {
  display: grid;
  grid-template-columns: 160px minmax(0, 1fr);
  gap: 18px;
  align-items: baseline;
  padding: 10px 0;
  border-bottom: 1px solid var(--line);
}

.type-token {
  color: var(--t3);
  font-family: var(--mono);
  font-size: var(--fs11);
  white-space: nowrap;
}

.type-sample {
  min-width: 0;
  line-height: 1.25;
  overflow-wrap: anywhere;
}

.weight-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 14px 24px;
  margin-top: 22px;
}

.weight-item {
  min-width: 0;
  padding-top: 12px;
  border-top: 1px solid var(--line);
}

.weight-sample {
  margin-top: 8px;
  font-size: var(--fs18);
  line-height: 1.4;
  overflow-wrap: anywhere;
}

.type-meta {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 20px;
  margin-top: 22px;
}

.type-meta-box {
  min-width: 0;
  padding-top: 12px;
  border-top: 1px solid var(--line);
}

.num-demo {
  display: flex;
  flex-wrap: wrap;
  gap: 8px 18px;
  color: var(--t1);
  font-size: var(--fs18);
}

.dev-code {
  display: block;
  padding: 14px 16px;
  border-radius: 16px;
  background: var(--fill);
  color: var(--t1);
  font-family: var(--mono);
  font-size: var(--fs13);
  line-height: 1.65;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.icon-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(76px, 1fr));
  gap: 8px;
  margin-top: 22px;
}

.icon-cell {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 8px;
  min-width: 0;
  padding: 14px 6px 12px;
  border-radius: 16px;
  background: var(--fill);
  color: var(--t1);
  font-size: var(--fs26);
}

.icon-cell span {
  max-width: 100%;
  overflow: hidden;
  color: var(--t3);
  font-family: var(--mono);
  font-size: var(--fs11);
  text-overflow: ellipsis;
  white-space: nowrap;
}

.promo-list {
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.promo-item {
  display: flex;
  align-items: center;
  gap: 10px;
}

.promo-item .mono {
  color: var(--t3);
  font-size: var(--fs11);
}

.progress-demo {
  display: flex;
  align-items: center;
  gap: 16px;
  min-width: 0;
}

.progress-demo-body {
  display: flex;
  flex: 1;
  flex-direction: column;
  gap: 8px;
  min-width: 0;
}

.progress-demo-body .num {
  font-size: var(--fs14);
}

.demo-score-row {
  display: flex;
  flex-wrap: wrap;
  align-items: flex-start;
  gap: 28px;
}

.poster-demo,
.wide-demo {
  min-width: 0;
}

.sheet-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  margin-top: 16px;
  font-size: var(--fs14);
}

.drawer-demo {
  padding: 28px;
}

.drawer-head {
  display: flex;
  align-items: flex-start;
  gap: 18px;
  margin-bottom: 22px;
}

.drawer-poster {
  display: grid;
  flex: none;
  place-items: center;
  width: 104px;
  aspect-ratio: 2 / 3;
  border-radius: 14px;
  background: var(--fill);
  color: var(--t3);
  font-size: var(--fs26);
  box-shadow: inset 0 0 0 1px var(--line);
}

.drawer-head h3 {
  margin: 6px 0 8px;
  font-size: var(--fs26);
  font-weight: var(--w3);
  line-height: 1.2;
}

.drawer-head p {
  color: var(--t2);
  font-size: var(--fs14);
  line-height: 1.65;
}

.drawer-kicker {
  color: var(--t3);
  font-family: var(--mono);
  font-size: var(--fs11);
  letter-spacing: 0.08em;
}

.drawer-badges {
  margin-top: 12px;
}

.drawer-section {
  margin-top: 18px;
  padding-top: 16px;
  border-top: 1px solid var(--line);
}

.drawer-section .demo-label {
  margin-bottom: 10px;
}

.dev-footer {
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  gap: 8px 18px;
  margin-top: 64px;
  padding-top: 20px;
  border-top: 1px solid var(--line);
  color: var(--t3);
  font-size: var(--fs13);
}

@container app (max-width: 1080px) {
  .dev-hero {
    grid-template-columns: minmax(0, 1fr);
    align-items: start;
  }
}

@container app (max-width: 700px) {
  .dev-page {
    padding: calc(var(--sat) + 70px) var(--px) 164px;
  }

  .dev-hero {
    gap: 24px;
    padding-bottom: 24px;
  }

  .dev-hero h1 {
    font-size: var(--fs34);
  }

  .dev-lead {
    font-size: var(--fs14);
  }

  .dev-toolbar {
    padding: 16px;
    border-radius: 22px;
  }

  .toolbar-row--stack {
    flex-direction: column;
    align-items: stretch;
  }

  .dev-section {
    margin-top: 38px;
  }

  .dev-section-head h2 {
    font-size: var(--fs22);
  }

  .type-row {
    grid-template-columns: 104px minmax(0, 1fr);
    gap: 10px;
  }

  .weight-grid,
  .type-meta {
    grid-template-columns: minmax(0, 1fr);
  }

  .drawer-demo {
    padding: 34px 22px 24px;
  }

  .drawer-head {
    flex-direction: column;
  }

  .drawer-poster {
    width: 84px;
  }

  .drawer-head h3 {
    font-size: var(--fs22);
  }

  .dev-footer {
    margin-top: 46px;
  }
}
</style>
