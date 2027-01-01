<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref, watch } from 'vue'
import { ensureResourceCookie, errorMessage, musicApi } from '../../api/client'
import type { ScannedAudioFile } from '../../api/types'
import AppButton from '../AppButton.vue'
import Icon from '../Icon.vue'
import TextField from '../TextField.vue'
import { formatMoment, formatNumber } from '../../lib/format'
import {
  buildAlbumGroup,
  formatAudioQuality,
  groupAlbums,
  MUSIC_SCAN_MAX_FILES,
  readMusicLibrary,
  writeMusicLibrary,
  type AlbumGroup,
  type MusicLibraryCache,
} from '../../lib/music'
import { setPageAmbient } from '../../stores/ambient'
import AlbumDetail from './AlbumDetail.vue'

const props = defineProps<{ userId: number | null }>()

const pathInput = ref('')
const cache = ref<MusicLibraryCache | null>(null)
const scanning = ref(false)
const scanError = ref<string | null>(null)
const pathError = ref<string | null>(null)
const cookieReady = ref(false)
const coverEpoch = ref(0)
/** 封面失败次数；短暂的失败隔一会儿重试，超过上限才显示占位。 */
const coverFailures = reactive(new Map<string, number>())
const COVER_RETRY_DELAYS = [2000, 8000]
const coverTimers = new Set<number>()
/** 已经扫描过时目录输入框收起来，点「更换目录」才出现。 */
const editingPath = ref(false)

/** 当前打开的专辑以打开那一刻的文件路径快照为准，标签改写后详情也不会跳走。 */
const openPaths = ref<string[] | null>(null)
const detailKey = ref(0)

let cookieGeneration = 0

const scan = computed(() => cache.value?.scan ?? null)

const groups = computed(() => (scan.value ? groupAlbums(scan.value.files) : []))

const fileByPath = computed(() => {
  const map = new Map<string, ScannedAudioFile>()
  if (scan.value) {
    for (const file of scan.value.files) map.set(file.path, file)
  }
  return map
})

const openFiles = computed(() => {
  if (!openPaths.value) return []
  const files: ScannedAudioFile[] = []
  for (const path of openPaths.value) {
    const file = fileByPath.value.get(path)
    if (file) files.push(file)
  }
  return files
})

const currentAlbum = computed(() =>
  openPaths.value && openFiles.value.length > 0 ? buildAlbumGroup(openFiles.value) : null,
)

const savedAtText = computed(() =>
  cache.value ? formatMoment(new Date(cache.value.savedAt)) : '',
)

watch(pathInput, (value) => {
  if (value.trim() !== '') pathError.value = null
})

function scrollToTop(): void {
  const scroller = document.getElementById('app-content')
  if (scroller) scroller.scrollTop = 0
  else window.scrollTo(0, 0)
}

function loadForUser(id: number | null): void {
  openPaths.value = null
  scanError.value = null
  pathError.value = null
  resetCovers()
  editingPath.value = false
  cookieReady.value = false
  cookieGeneration += 1
  if (id === null) {
    cache.value = null
    pathInput.value = ''
    return
  }
  const stored = readMusicLibrary(id)
  cache.value = stored
  pathInput.value = stored?.path ?? ''
}

/**
 * 刷新资源 Cookie（封面端点只认它）。失败不阻塞页面：封面会回退到占位。
 * 封面要等这次尝试结束后才挂载，避免第一次请求带着过期 Cookie 白白失败。
 */
async function refreshCookie(): Promise<void> {
  const generation = ++cookieGeneration
  try {
    await ensureResourceCookie()
  } catch {
    // 刷新失败时仍然把封面挂上去，让图片加载失败后走占位。
  }
  if (generation === cookieGeneration) cookieReady.value = true
}

function persist(): void {
  if (props.userId === null || !cache.value) return
  writeMusicLibrary(props.userId, cache.value)
}

async function runScan(): Promise<void> {
  if (scanning.value) return
  const path = pathInput.value.trim()
  if (!path) {
    pathError.value = '先填写音乐目录'
    return
  }
  pathError.value = null
  scanError.value = null
  scanning.value = true
  const forUser = props.userId
  if (forUser === null) {
    scanning.value = false
    return
  }
  try {
    const result = await musicApi.scan({ path, max_files: MUSIC_SCAN_MAX_FILES })
    // 先刷新资源 Cookie，再更新封面显示（失败也继续，让封面走占位）。
    await refreshCookie()
    // 请求期间切换了账号时丢弃这次结果，不能把上一个账号的扫描写进新账号的缓存。
    if (props.userId !== forUser) return
    const next: MusicLibraryCache = { path, savedAt: Date.now(), scan: result }
    cache.value = next
    pathInput.value = path
    editingPath.value = false
    resetCovers()
    coverEpoch.value += 1
    persist()
  } catch (error) {
    // 保留上一次的扫描结果，只在资料库区顶部说明这次失败。
    scanError.value = errorMessage(error, '扫描资料库失败，请稍后重试')
  } finally {
    scanning.value = false
  }
}

function openAlbum(group: AlbumGroup): void {
  // 扫描进行中先不切换，避免扫描结果回来时详情引用的旧文件被换掉。
  if (scanning.value) return
  openPaths.value = group.files.map((file) => file.path)
  detailKey.value += 1
  scrollToTop()
}

function closeAlbum(): void {
  openPaths.value = null
  scrollToTop()
}

function resetCovers(): void {
  coverTimers.forEach((timer) => window.clearTimeout(timer))
  coverTimers.clear()
  coverFailures.clear()
}

/** 正在等待重试或已经放弃的封面都先显示占位。 */
function onCoverError(path: string): void {
  const failures = Math.floor(coverFailures.get(path) ?? 0)
  coverFailures.set(path, failures + 0.5)
  const delay = COVER_RETRY_DELAYS[failures]
  if (delay === undefined) return
  const timer = window.setTimeout(() => {
    coverTimers.delete(timer)
    coverFailures.set(path, failures + 1)
  }, delay)
  coverTimers.add(timer)
}

function showCover(track: ScannedAudioFile): boolean {
  return cookieReady.value && Number.isInteger(coverFailures.get(track.path) ?? 0)
}

onBeforeUnmount(resetCovers)

watch(
  () => {
    const track = (currentAlbum.value ?? groups.value[0])?.firstTrack
    return track && showCover(track) ? musicApi.coverUrl(track.path) : null
  },
  (image) => setPageAmbient('music', image),
  { immediate: true },
)

onMounted(() => {
  loadForUser(props.userId)
  if (props.userId !== null) void refreshCookie()
})

watch(
  () => props.userId,
  (id) => {
    loadForUser(id)
    if (id !== null) void refreshCookie()
  },
)
</script>

<template>
  <AlbumDetail
    v-if="currentAlbum"
    :key="detailKey"
    :files="currentAlbum.files"
    :cover-ready="cookieReady"
    @back="closeAlbum"
    @persist="persist"
  />

  <div v-else class="wrap">
    <header class="ph">
      <div>
        <h1>音乐</h1>
        <p v-if="cache && scan" class="music-lead num" :title="scan.root">
          {{ formatNumber(scan.total_files) }} 首曲目，{{ savedAtText }} 扫描
          <template v-if="scan.skipped > 0">，跳过 {{ formatNumber(scan.skipped) }} 个条目</template>
        </p>
        <p v-else class="music-lead">扫描服务器上的音乐目录，按专辑查看并写回标签。</p>
      </div>
      <div v-if="cache && scan && !editingPath" class="music-actions">
        <AppButton label="更换目录" variant="sec" size="sm" :disabled="scanning" @click="editingPath = true" />
        <AppButton
          label="扫描资料库"
          icon="scan"
          variant="sec"
          size="sm"
          :state="scanning ? 'loading' : 'idle'"
          loading-text="扫描中…"
          :disabled="scanning"
          @click="runScan"
        />
      </div>
    </header>

    <section class="music-library" aria-label="本地资料库">
      <p v-if="scanError" class="music-inline-error" role="alert">{{ scanError }}</p>

      <form v-if="!cache || !scan || editingPath" class="music-scan" novalidate @submit.prevent="runScan">
        <TextField
          v-model="pathInput"
          class="music-scan-field"
          label="音乐目录"
          name="music-path"
          placeholder="填写服务器上的音乐目录绝对路径"
          :error="pathError ?? undefined"
          :disabled="scanning"
        />
        <AppButton
          class="music-scan-submit"
          label="扫描资料库"
          icon="scan"
          variant="pri"
          type="submit"
          :state="scanning ? 'loading' : 'idle'"
          loading-text="扫描中…"
          :disabled="scanning"
        />
      </form>

      <p v-if="scan?.truncated" class="music-summary-warn" role="status">
        只返回了前 2000 个文件，超过的部分请分目录扫描
      </p>

      <div v-if="!cache || !scan" class="music-empty">
        <span class="music-empty-icon" aria-hidden="true"><Icon name="disc" /></span>
        <p class="music-empty-title">还没有扫描过资料库</p>
        <p class="music-empty-desc">填写服务器上的音乐目录，然后点「扫描资料库」。</p>
      </div>

      <div v-else-if="scan.files.length === 0" class="music-empty">
        <span class="music-empty-icon" aria-hidden="true"><Icon name="disc" /></span>
        <p class="music-empty-title">这个目录里没有找到音频文件</p>
        <p class="music-empty-desc">换一个包含音频文件的目录再扫描。</p>
      </div>

      <div v-else class="music-wall">
        <button
          v-for="group in groups"
          :key="group.key"
          type="button"
          class="music-card"
          :disabled="scanning"
          @click="openAlbum(group)"
        >
          <span class="music-card-cover">
            <span class="music-cover-fallback" aria-hidden="true"><Icon name="disc" /></span>
            <img
              v-if="showCover(group.firstTrack)"
              :key="`${coverEpoch}:${group.firstTrack.path}`"
              :src="musicApi.coverUrl(group.firstTrack.path)"
              crossorigin="anonymous"
              loading="lazy"
              decoding="async"
              :alt="group.title"
              @error="onCoverError(group.firstTrack.path)"
            />
          </span>
          <span class="music-card-body">
            <b class="music-card-title">{{ group.title }}</b>
            <span class="music-card-artist">
              {{
                group.unknown
                  ? `${formatNumber(group.files.length)} 首曲目缺少标签`
                  : group.artist
              }}
            </span>
            <em class="music-card-quality">{{
              formatAudioQuality(group.firstTrack.tags, group.firstTrack.path)
            }}</em>
          </span>
        </button>
      </div>
    </section>
  </div>
</template>
