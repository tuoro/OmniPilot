<script setup lang="ts">
import { computed, onBeforeUnmount } from 'vue'
import AppButton from '../../components/AppButton.vue'
import Icon from '../../components/Icon.vue'
import ProgressBar from '../../components/ProgressBar.vue'
import { amb } from '../../lib/ambient'
import {
  DEMO_TITLES,
  HERO_IMAGES,
  POSTER_IMAGES,
  SHELL_PAGE_BY_ID,
  WIDE_IMAGES,
  type ShellPageId,
} from '../../lib/demoAssets'
import { useShell } from '../../stores/shell'
import { useAuth } from '../../stores/auth'

const props = defineProps<{
  page: ShellPageId
}>()

const {
  paletteOpen,
  activeDownloads,
  activeTracked,
  downloads,
  tracked,
  completion,
  lastInspectionLabel,
  searchQuery,
  searchRecognition,
  finishDownload,
  resetDemoDownloads,
  inspectAllTrackings,
  formatRemaining,
  formatEpisode,
} = useShell()
const { engineStatusLabel, engineVersion } = useAuth()

const config = computed(() => SHELL_PAGE_BY_ID[props.page])
const posters = computed(() => DEMO_TITLES)
const hasActiveDownload = computed(() => activeDownloads.value.length > 0)

let hoverTimer: number | undefined

function hoverAmbient(id: ShellPageId, event: PointerEvent): void {
  if (event.pointerType !== 'mouse') return
  if (hoverTimer !== undefined) window.clearTimeout(hoverTimer)
  hoverTimer = window.setTimeout(() => {
    hoverTimer = undefined
    amb(id, props.page === 'home' ? 0.62 : 0.42)
  }, 190)
}

function leaveAmbient(event?: PointerEvent): void {
  if (event && event.pointerType !== 'mouse') return
  if (hoverTimer !== undefined) {
    window.clearTimeout(hoverTimer)
    hoverTimer = undefined
  }
  amb(config.value.id, config.value.ambientOpacity)
}

onBeforeUnmount(() => {
  if (hoverTimer !== undefined) window.clearTimeout(hoverTimer)
})

function finishNextDownload(): void {
  const task = activeDownloads.value[0]
  if (task) finishDownload(task.id)
}

function resetDownloads(): void {
  resetDemoDownloads()
}

function downloadStateLabel(state: 'downloading' | 'paused' | 'completed'): string {
  if (state === 'downloading') return '下载中'
  if (state === 'paused') return '已暂停'
  return '已完成'
}
</script>

<template>
  <div class="op-view" :class="`op-view--${config.id}`">
    <section class="op-hero">
      <div class="hm op-hero-media">
        <img
          class="op-hero-img"
          :src="HERO_IMAGES[config.id]"
          alt=""
          crossorigin="anonymous"
        />
      </div>
      <div class="op-hero-shade" aria-hidden="true"></div>
      <div class="op-hero-copy">
        <p class="op-kicker mono">{{ config.kicker }}</p>
        <h1>{{ config.title }}</h1>
        <p class="op-lead">{{ config.subtitle }}</p>
        <div class="op-hero-actions">
          <AppButton
            v-if="config.id === 'home'"
            label="模拟下载完成"
            variant="pri"
            size="sm"
            icon="check"
            :disabled="!hasActiveDownload"
            @click="finishNextDownload"
          />
          <AppButton
            label="打开命令面板"
            variant="glass"
            size="sm"
            icon="search"
            @click="paletteOpen = true"
          />
        </div>
      </div>
    </section>

    <div class="op-wrap">
      <section class="op-section op-section--first" aria-labelledby="glass-preview-heading">
        <div class="op-section-head">
          <h2 id="glass-preview-heading">液态玻璃与背景光</h2>
          <span>真实采样 · 中性演示图</span>
        </div>
        <div class="op-media-panel">
          <img
            class="op-media-img"
            :src="WIDE_IMAGES[config.id]"
            alt=""
            crossorigin="anonymous"
            data-glass-source
          />
          <div class="op-media-copy">
            <span class="op-chip"><Icon name="ai" /> WebGL 折射</span>
            <h3>滚动页面，让顶栏从这张图上滑过</h3>
            <p>浅色主题下观察顶栏字色自动反色；打开「降低透明度」时玻璃自动退回实底。</p>
          </div>
        </div>
      </section>

      <section class="op-section" aria-labelledby="demo-strip-heading">
        <div class="op-section-head">
          <h2 id="demo-strip-heading">中性演示内容</h2>
          <span>悬停或横向滚动可触发背景光与玻璃重绘</span>
        </div>
        <div class="op-strip">
          <article
            v-for="title in posters"
            :key="title.id"
            class="op-poster"
            @pointerenter="hoverAmbient(title.ambientId, $event)"
            @pointerleave="leaveAmbient($event)"
          >
            <img
              class="op-poster-img"
              :src="POSTER_IMAGES[title.ambientId]"
              alt=""
              crossorigin="anonymous"
            />
            <div class="op-poster-copy">
              <b>{{ title.title }}</b>
              <span>{{ title.meta }}</span>
            </div>
          </article>
        </div>
      </section>

      <section v-if="config.id === 'home'" class="op-section" aria-labelledby="capsule-demo-heading">
        <div class="op-section-head">
          <h2 id="capsule-demo-heading">下载胶囊验收</h2>
          <span>等待入库 → 已入库 5 秒</span>
        </div>
        <div class="op-card-grid">
          <div class="op-card">
            <h3>下载完成，等待入库</h3>
            <p>点击「模拟下载完成」后，胶囊先显示等待入库；模拟入库记录出现后切换为「已入库」，并停留 5 秒。</p>
            <div class="op-card-actions">
              <AppButton
                label="模拟下载完成"
                variant="sec"
                size="sm"
                icon="check"
                :disabled="!hasActiveDownload"
                @click="finishNextDownload"
              />
              <AppButton label="重置演示任务" variant="sec" size="sm" icon="undo" @click="resetDownloads" />
            </div>
          </div>
          <div class="op-card">
            <h3>手机滚动联动</h3>
            <p>在手机宽度下向下滚动，底部标签栏收起为单圆，下载胶囊落到两个圆之间；向上滚动恢复完整标签栏。</p>
            <p class="op-card-note">
              当前下载 {{ activeDownloads.length }} 个 · 追更 {{ activeTracked.length }} 个
            </p>
          </div>
        </div>
      </section>

      <section v-else-if="config.id === 'search'" class="op-section" aria-labelledby="search-demo-heading">
        <div class="op-section-head">
          <h2 id="search-demo-heading">最近识别</h2>
          <span>命令面板演示数据</span>
        </div>
        <div class="op-card">
          <template v-if="searchRecognition">
            <h3>{{ searchRecognition.title }}</h3>
            <p class="op-mono op-raw">{{ searchQuery }}</p>
            <dl v-if="searchRecognition.fields.length" class="op-fields">
              <div v-for="field in searchRecognition.fields" :key="field.key" class="op-field">
                <dt>{{ field.label }}</dt>
                <dd>{{ field.value }}</dd>
              </div>
            </dl>
            <p v-else class="op-card-note">仅识别到片名，可在命令面板查看候选影片。</p>
          </template>
          <template v-else>
            <h3>还没有识别记录</h3>
            <p>按 ⌘K / Ctrl+K 打开命令面板，点击一条「粘贴试试」，再执行「搜索片源」。</p>
            <div class="op-card-actions">
              <AppButton label="打开命令面板" variant="sec" size="sm" icon="search" @click="paletteOpen = true" />
            </div>
          </template>
        </div>
      </section>

      <section v-else-if="config.id === 'track'" class="op-section" aria-labelledby="track-demo-heading">
        <div class="op-section-head">
          <h2 id="track-demo-heading">追更演示</h2>
          <span>最近巡检：{{ lastInspectionLabel }}</span>
        </div>
        <div class="op-card">
          <ul class="op-track-list">
            <li v-for="item in tracked" :key="item.id" class="op-track-row">
              <img :src="POSTER_IMAGES[item.ambientId]" alt="" crossorigin="anonymous" />
              <div>
                <b>{{ item.title }}</b>
                <span>{{ item.meta }}</span>
              </div>
              <span class="op-track-status" :class="{ done: item.status === 'completed' }">
                {{ item.status === 'completed' ? '已完结' : '追更中' }}
              </span>
            </li>
          </ul>
          <div class="op-card-actions">
            <AppButton label="巡检全部追更" variant="sec" size="sm" icon="scan" @click="inspectAllTrackings" />
            <AppButton label="打开命令面板" variant="sec" size="sm" icon="search" @click="paletteOpen = true" />
          </div>
        </div>
      </section>

      <section v-else-if="config.id === 'transfer'" class="op-section" aria-labelledby="transfer-demo-heading">
        <div class="op-section-head">
          <h2 id="transfer-demo-heading">下载与入库演示</h2>
          <span>本页隐藏下载胶囊</span>
        </div>
        <div class="op-card">
          <ul class="op-download-list">
            <li v-for="task in downloads" :key="task.id" class="op-download-row">
              <img :src="WIDE_IMAGES[task.ambientId]" alt="" crossorigin="anonymous" />
              <div class="op-download-copy">
                <b>{{ task.title }} {{ formatEpisode(task.episode) }}</b>
                <span>
                  {{ downloadStateLabel(task.state) }} · {{ Math.round(task.progress) }}%
                  <template v-if="task.state === 'downloading'"> · {{ formatRemaining(task) }}</template>
                </span>
                <ProgressBar :value="task.progress" :aria-label="`${task.title} 下载进度`" />
              </div>
            </li>
          </ul>
          <p v-if="completion" class="op-card-note">
            {{ completion.phase === 'waiting' ? '下载完成，等待入库' : '已入库' }} · {{ completion.task.title }}
          </p>
          <div class="op-card-actions">
            <AppButton
              label="模拟下载完成"
              variant="sec"
              size="sm"
              icon="check"
              :disabled="!hasActiveDownload"
              @click="finishNextDownload"
            />
            <AppButton label="重置演示任务" variant="sec" size="sm" icon="undo" @click="resetDownloads" />
          </div>
        </div>
      </section>

      <section v-else-if="config.id === 'music'" class="op-section" aria-labelledby="music-demo-heading">
        <div class="op-section-head">
          <h2 id="music-demo-heading">中性演示封面</h2>
          <span>无版权素材 · 仅用于验证外壳</span>
        </div>
        <div class="op-album-grid">
          <article
            v-for="(title, index) in posters.slice(0, 3)"
            :key="title.id"
            class="op-album"
            @pointerenter="hoverAmbient(title.ambientId, $event)"
            @pointerleave="leaveAmbient($event)"
          >
            <img :src="POSTER_IMAGES[title.ambientId]" alt="" crossorigin="anonymous" />
            <div>
              <b>{{ ['清晨通勤', '夜读背景音', '雨天手记'][index] }}</b>
              <span>{{ title.title }} · 演示歌单</span>
            </div>
          </article>
        </div>
      </section>

      <section v-else-if="config.id === 'control'" class="op-section" aria-labelledby="control-demo-heading">
        <div class="op-section-head">
          <h2 id="control-demo-heading">控制中心占位</h2>
          <span>引擎与优先级入口</span>
        </div>
        <div class="op-card-grid">
          <div id="priority-profiles" class="op-card op-anchor" tabindex="-1">
            <h3>优先级方案</h3>
            <p>命令面板中的「管理优先级方案」会定位到这里。正式方案管理将在控制中心步骤接入。</p>
            <p class="op-card-note">演示方案：画质优先 · 体积优先 · 做种健康优先</p>
          </div>
          <div class="op-card">
            <h3>引擎状态</h3>
            <p>
              {{ engineStatusLabel }}<template v-if="engineVersion"> · 版本 v{{ engineVersion }}</template>
            </p>
            <p class="op-card-note">
              后台任务：{{ activeDownloads.length }} 个下载 · {{ activeTracked.length }} 个追更
            </p>
          </div>
        </div>
        <pre class="code op-code" aria-label="中性配置示例">{
  "mode": "demo",
  "features": ["search", "track", "transfer"]
}</pre>
      </section>

      <footer class="op-footer">
        <span>Step 2 · 应用外壳占位视图</span>
        <span>仅使用中性演示数据，所有图片均为运行时生成的非版权渐变图。</span>
      </footer>
    </div>
  </div>
</template>
