<script setup lang="ts">
import { computed, reactive, ref } from 'vue'
import { errorMessage, musicApi } from '../../api/client'
import type { MusicRelease, MusicSearchItem, ScannedAudioFile } from '../../api/types'
import AppButton from '../AppButton.vue'
import Icon from '../Icon.vue'
import TextField from '../TextField.vue'
import { formatBytes, formatScore } from '../../lib/format'
import {
  albumArtistName,
  albumName,
  applyTagPayload,
  buildAlbumGroup,
  buildEditPayload,
  buildMatchPayload,
  editYearError,
  formatAudioQuality,
  formatBitrate,
  formatReleaseDate,
  formatTotalDuration,
  formatTrackDuration,
  labelsText,
  matchQuery,
  relativeDirectory,
  releaseYear,
  tagPayloadHasChanges,
  totalDurationSeconds,
  totalFileBytes,
  trackDisplayTitle,
  trackNumber,
  type AlbumEditValues,
  type PendingTagWrite,
} from '../../lib/music'

interface WriteOutcome {
  succeeded: string[]
  failed: { title: string; reason: string }[]
  failedPaths: string[]
}

interface DiffField {
  label: string
  oldValue: string
  newValue: string
}

interface DiffTrack {
  key: string
  number: number
  oldTitle: string | null
  newTitle: string | null
}

const props = defineProps<{
  files: ScannedAudioFile[]
  coverReady: boolean
}>()

const emit = defineEmits<{
  back: []
  persist: []
}>()

const album = computed(() => buildAlbumGroup(props.files))
const firstTrack = computed(() => props.files[0] ?? null)

const qualityText = computed(() => {
  const first = firstTrack.value
  return first ? formatAudioQuality(first.tags, first.path) : '—'
})
const bitrateText = computed(() => formatBitrate(firstTrack.value?.tags.bitrate_kbps))
const yearText = computed(() => {
  const year = firstTrack.value?.tags.year
  return year === null || year === undefined ? '—' : String(year)
})
const genreText = computed(() => firstTrack.value?.tags.genre?.trim() || '—')
const durationText = computed(() => formatTotalDuration(totalDurationSeconds(props.files)))
const sizeText = computed(() => formatBytes(totalFileBytes(props.files)))
const directoryText = computed(
  () => relativeDirectory(firstTrack.value?.relative_path ?? '') || '—',
)
const firstPathText = computed(() => firstTrack.value?.relative_path || '—')

const detailCoverFailed = ref(false)

/* ---------- 编辑标签 ---------- */

const editing = ref(false)
const editError = ref<string | null>(null)
const edit = reactive<AlbumEditValues>({
  album: '',
  album_artist: '',
  artist: '',
  year: '',
  genre: '',
  titles: [],
})

const editPending = computed<PendingTagWrite[]>(() => {
  if (!editing.value) return []
  const plan: PendingTagWrite[] = []
  props.files.forEach((file, index) => {
    const payload = buildEditPayload(file, index, edit)
    if (payload) plan.push({ file, payload })
  })
  return plan
})

/* ---------- MusicBrainz 匹配 ---------- */

const matchOpen = ref(false)
const matchSearching = ref(false)
const matchError = ref<string | null>(null)
const candidates = ref<MusicSearchItem[]>([])
const hasSearched = ref(false)
const selectedMbid = ref<string | null>(null)
const selectedItem = ref<MusicSearchItem | null>(null)
const release = ref<MusicRelease | null>(null)
const releaseLoading = ref(false)
const releaseError = ref<string | null>(null)
/** 上一次写入失败的文件；再次点写入时只重试这些文件。 */
const matchRetryPaths = ref<string[] | null>(null)

let matchToken = 0
let releaseToken = 0

const matchPlan = computed<PendingTagWrite[]>(() => {
  const current = release.value
  if (!current) return []
  const plan: PendingTagWrite[] = []
  props.files.forEach((file, index) => {
    const payload = buildMatchPayload(file, current, index)
    if (tagPayloadHasChanges(payload)) plan.push({ file, payload })
  })
  return plan
})

const matchPending = computed<PendingTagWrite[]>(() => {
  const retryPaths = matchRetryPaths.value
  if (!retryPaths) return matchPlan.value
  const pending = new Set(retryPaths)
  return matchPlan.value.filter((entry) => pending.has(entry.file.path))
})

/** 差异对照里的「旧值」：默认取首曲目；部分失败重试时取仍在待写的曲目。 */
const diffOldSource = computed(() => {
  const retryPaths = matchRetryPaths.value
  if (retryPaths) {
    const pending = new Set(retryPaths)
    const stillFailing = props.files.find((file) => pending.has(file.path))
    if (stillFailing) return stillFailing
  }
  return firstTrack.value
})

const diffFields = computed<DiffField[]>(() => {
  const current = release.value
  const first = diffOldSource.value
  if (!current || !first) return []
  const oldYear = first.tags.year
  const newYear = releaseYear(current.date)
  return [
    {
      label: '专辑名',
      oldValue: albumName(first.tags) || '—',
      newValue: current.title.trim() || '—',
    },
    {
      label: '艺人',
      oldValue: albumArtistName(first.tags) || '—',
      newValue: current.artist?.trim() || '—',
    },
    {
      label: '年份',
      oldValue: oldYear === null ? '—' : String(oldYear),
      newValue: newYear === null ? '—' : String(newYear),
    },
    { label: '地区', oldValue: '—', newValue: current.country?.trim() || '—' },
    { label: '厂牌', oldValue: '—', newValue: labelsText(current.labels) },
    { label: '发行日期', oldValue: '—', newValue: formatReleaseDate(current.date) },
  ]
})

const diffTracks = computed<DiffTrack[]>(() => {
  const current = release.value
  if (!current) return []
  const total = Math.max(props.files.length, current.tracks.length)
  const rows: DiffTrack[] = []
  for (let index = 0; index < total; index++) {
    const file: ScannedAudioFile | undefined = props.files[index]
    const track = current.tracks[index]
    rows.push({
      key: `diff-${index}`,
      number: index + 1,
      oldTitle: file ? file.tags.title?.trim() || '—' : null,
      newTitle: track ? track.title.trim() || '—' : null,
    })
  }
  return rows
})

/* ---------- 逐曲写入 ---------- */

const writing = ref(false)
const writeProgress = ref<{ current: number; total: number } | null>(null)
const writeNotice = ref<WriteOutcome | null>(null)
const writeLoadingText = computed(() => {
  const progress = writeProgress.value
  return progress ? `写入中 ${progress.current} / ${progress.total}` : '写入中'
})

async function runWrites(plan: PendingTagWrite[]): Promise<WriteOutcome> {
  const succeeded: string[] = []
  const failed: { title: string; reason: string }[] = []
  const failedPaths: string[] = []
  writing.value = true
  writeProgress.value = { current: 1, total: plan.length }
  try {
    for (let index = 0; index < plan.length; index++) {
      const entry = plan[index]
      writeProgress.value = { current: index + 1, total: plan.length }
      try {
        await musicApi.tag(entry.payload)
        // 成功一首就更新内存里的标签并写回缓存，失败的文件保持原样。
        applyTagPayload(entry.file, entry.payload)
        emit('persist')
        succeeded.push(trackDisplayTitle(entry.file))
      } catch (error) {
        failed.push({
          title: trackDisplayTitle(entry.file),
          reason: errorMessage(error, '写入失败，请稍后重试'),
        })
        failedPaths.push(entry.file.path)
      }
    }
  } finally {
    writing.value = false
    writeProgress.value = null
  }
  return { succeeded, failed, failedPaths }
}

/* ---------- 操作 ---------- */

function goBack(): void {
  if (writing.value) return
  emit('back')
}

function closeMatchState(): void {
  matchToken += 1
  releaseToken += 1
  matchOpen.value = false
  matchSearching.value = false
  matchError.value = null
  candidates.value = []
  hasSearched.value = false
  selectedMbid.value = null
  selectedItem.value = null
  release.value = null
  releaseLoading.value = false
  releaseError.value = null
  matchRetryPaths.value = null
}

function closeMatch(): void {
  if (writing.value) return
  closeMatchState()
}

function toggleMatch(): void {
  if (writing.value) return
  if (matchOpen.value) {
    closeMatchState()
    return
  }
  writeNotice.value = null
  matchOpen.value = true
  void runMatchSearch()
}

async function runMatchSearch(): Promise<void> {
  if (writing.value) return
  const group = album.value
  const query = group ? matchQuery(group) : ''
  matchToken += 1
  releaseToken += 1
  matchSearching.value = false
  matchError.value = null
  candidates.value = []
  hasSearched.value = false
  selectedMbid.value = null
  selectedItem.value = null
  release.value = null
  releaseLoading.value = false
  releaseError.value = null
  matchRetryPaths.value = null
  if (!query) {
    matchError.value = '这个专辑没有可用于查询的标题'
    return
  }
  const token = ++matchToken
  matchSearching.value = true
  try {
    const response = await musicApi.search({ q: query, kind: 'release', limit: 10 })
    if (token !== matchToken) return
    candidates.value = response.items
    hasSearched.value = true
  } catch (error) {
    if (token !== matchToken) return
    matchError.value = errorMessage(error, 'MusicBrainz 查询失败，请稍后重试')
  } finally {
    if (token === matchToken) matchSearching.value = false
  }
}

async function selectCandidate(item: MusicSearchItem): Promise<void> {
  if (writing.value) return
  selectedMbid.value = item.mbid
  selectedItem.value = item
  release.value = null
  releaseError.value = null
  releaseLoading.value = true
  matchRetryPaths.value = null
  writeNotice.value = null
  const token = ++releaseToken
  try {
    const detail = await musicApi.release(item.mbid)
    if (token !== releaseToken) return
    release.value = detail
  } catch (error) {
    if (token !== releaseToken) return
    releaseError.value = errorMessage(error, '发行版详情没有加载出来，请稍后重试')
  } finally {
    if (token === releaseToken) releaseLoading.value = false
  }
}

function retryRelease(): void {
  const item = selectedItem.value
  if (item) void selectCandidate(item)
}

function startEdit(): void {
  if (writing.value) return
  const first = firstTrack.value
  edit.album = first?.tags.album ?? ''
  edit.album_artist = first?.tags.album_artist ?? ''
  edit.artist = first?.tags.artist ?? ''
  const year = first?.tags.year
  edit.year = year === null || year === undefined ? '' : String(year)
  edit.genre = first?.tags.genre ?? ''
  edit.titles = props.files.map((file) => file.tags.title ?? '')
  editError.value = null
  writeNotice.value = null
  closeMatchState()
  editing.value = true
}

function cancelEdit(): void {
  if (writing.value) return
  editing.value = false
  editError.value = null
}

async function saveEdit(): Promise<void> {
  if (writing.value || !editing.value) return
  const yearProblem = editYearError(edit.year)
  if (yearProblem) {
    editError.value = yearProblem
    return
  }
  editError.value = null
  const plan = editPending.value
  if (plan.length === 0) return
  writeNotice.value = null
  const outcome = await runWrites(plan)
  writeNotice.value = outcome
  if (outcome.failed.length === 0) {
    editing.value = false
  }
}

async function writeMatch(): Promise<void> {
  if (writing.value || !release.value) return
  const plan = matchPending.value
  if (plan.length === 0) return
  writeNotice.value = null
  const outcome = await runWrites(plan)
  writeNotice.value = outcome
  if (outcome.failed.length === 0) {
    // 全部写入成功：关闭候选与差异区，回到普通详情。
    closeMatchState()
  } else {
    // 保留差异区，下次只重试失败的文件。
    matchRetryPaths.value = outcome.failedPaths
  }
}
</script>

<template>
  <div class="wrap music-detail">
    <AppButton
      class="music-detail-back"
      label="返回资料库"
      icon="left"
      variant="sec"
      size="sm"
      :disabled="writing"
      @click="goBack"
    />

    <div class="music-detail-grid">
      <aside class="music-detail-side" aria-label="专辑信息">
        <div class="music-detail-cover">
          <span class="music-cover-fallback" aria-hidden="true"><Icon name="disc" /></span>
          <img
            v-if="coverReady && !detailCoverFailed && firstTrack"
            :src="musicApi.coverUrl(firstTrack.path)"
            crossorigin="anonymous"
            loading="lazy"
            decoding="async"
            :alt="album?.title ?? ''"
            @error="detailCoverFailed = true"
          />
        </div>

        <dl class="music-spec">
          <dt>音质</dt>
          <dd>{{ qualityText }}</dd>
          <template v-if="bitrateText">
            <dt>码率</dt>
            <dd>{{ bitrateText }}</dd>
          </template>
          <dt>年份</dt>
          <dd>{{ yearText }}</dd>
          <dt>流派</dt>
          <dd>{{ genreText }}</dd>
          <dt>曲目</dt>
          <dd>{{ props.files.length }} 首</dd>
          <dt>总时长</dt>
          <dd>{{ durationText }}</dd>
          <dt>文件大小</dt>
          <dd>{{ sizeText }}</dd>
          <dt>专辑目录</dt>
          <dd>{{ directoryText }}</dd>
          <dt>首曲目</dt>
          <dd>{{ firstPathText }}</dd>
        </dl>
      </aside>

      <div class="music-detail-main">
        <h1 class="music-detail-title">{{ album?.title ?? '—' }}</h1>
        <p v-if="album?.unknown" class="music-detail-sub">
          {{ props.files.length }} 首曲目缺少标签
        </p>
        <p v-else class="music-detail-sub">{{ album?.artist || '—' }}</p>

        <div v-if="!editing" class="music-actions">
          <AppButton
            :label="matchOpen ? '收起匹配' : '匹配 MusicBrainz'"
            icon="disc"
            :variant="album?.unknown ? 'pri' : 'sec'"
            :disabled="writing"
            @click="toggleMatch"
          />
          <AppButton
            label="编辑标签"
            icon="edit"
            variant="sec"
            :disabled="writing"
            @click="startEdit"
          />
        </div>

        <p
          v-if="writing && writeProgress"
          class="music-progress"
          role="status"
          aria-live="polite"
        >
          写入中 {{ writeProgress.current }} / {{ writeProgress.total }}
        </p>

        <div
          v-if="writeNotice"
          class="music-write-outcome"
          :role="writeNotice.failed.length > 0 ? 'alert' : 'status'"
        >
          <template v-if="writeNotice.failed.length === 0">
            <p class="music-write-success">已写入 {{ writeNotice.succeeded.length }} 首曲目</p>
          </template>
          <template v-else>
            <p class="music-write-partial">
              已写入 {{ writeNotice.succeeded.length }} 首，{{ writeNotice.failed.length }} 首失败
            </p>
            <div v-if="writeNotice.succeeded.length > 0">
              <p class="music-write-list-label">成功</p>
              <ul class="music-write-list">
                <li
                  v-for="(title, index) in writeNotice.succeeded"
                  :key="`ok-${index}`"
                >
                  {{ title }}
                </li>
              </ul>
            </div>
            <div>
              <p class="music-write-list-label">失败，可以再点一次保存重试</p>
              <ul class="music-write-list">
                <li
                  v-for="(item, index) in writeNotice.failed"
                  :key="`fail-${index}`"
                >
                  <b>{{ item.title }}</b>：{{ item.reason }}
                </li>
              </ul>
            </div>
          </template>
        </div>

        <section
          v-if="matchOpen && !editing"
          class="music-match"
          aria-label="MusicBrainz 匹配"
        >
          <div class="music-match-head">
            <h2 class="music-match-title">匹配 MusicBrainz</h2>
            <AppButton
              label="关闭"
              variant="sec"
              size="xs"
              :disabled="writing"
              @click="closeMatch"
            />
          </div>

          <p v-if="matchSearching" class="music-status" role="status">正在查询 MusicBrainz</p>
          <div v-else-if="matchError" class="music-error" role="alert">
            <p>{{ matchError }}</p>
            <AppButton
              label="重试"
              variant="sec"
              size="sm"
              :disabled="writing"
              @click="runMatchSearch"
            />
          </div>
          <p v-else-if="hasSearched && candidates.length === 0" class="music-muted">
            没有找到匹配的发行版
          </p>
          <ul v-else-if="candidates.length > 0" class="music-candidates">
            <li v-for="item in candidates" :key="item.mbid">
              <button
                type="button"
                class="music-candidate"
                :class="{ 'is-selected': selectedMbid === item.mbid }"
                :aria-pressed="selectedMbid === item.mbid ? 'true' : 'false'"
                :disabled="writing"
                @click="selectCandidate(item)"
              >
                <span class="music-candidate-score">
                  <small>匹配分</small>
                  <b class="num">{{ item.score === null ? '—' : formatScore(item.score) }}</b>
                </span>
                <span class="music-candidate-main">
                  <b class="music-candidate-title">{{ item.title }}</b>
                  <span class="music-candidate-meta">
                    <span>{{ item.artist || '—' }}</span>
                    <span v-if="item.year !== null">{{ item.year }}</span>
                  </span>
                </span>
                <span class="music-candidate-mark" aria-hidden="true">
                  <Icon v-if="selectedMbid === item.mbid" name="check" />
                </span>
              </button>
            </li>
          </ul>

          <p v-if="releaseLoading" class="music-status" role="status">正在加载发行版详情</p>
          <div v-else-if="releaseError" class="music-error" role="alert">
            <p>{{ releaseError }}</p>
            <AppButton
              label="重试"
              variant="sec"
              size="sm"
              :disabled="writing"
              @click="retryRelease"
            />
          </div>
          <div v-else-if="release" class="music-release-summary">
            <p class="music-release-name">
              <b>{{ release.title }}</b>
              <span>{{ release.artist || '—' }}</span>
            </p>
            <dl class="music-release-meta">
              <div>
                <dt>地区</dt>
                <dd>{{ release.country || '—' }}</dd>
              </div>
              <div>
                <dt>厂牌</dt>
                <dd>{{ labelsText(release.labels) }}</dd>
              </div>
              <div>
                <dt>发行日期</dt>
                <dd>{{ formatReleaseDate(release.date) }}</dd>
              </div>
              <div>
                <dt>状态</dt>
                <dd>{{ release.status || '—' }}</dd>
              </div>
            </dl>
          </div>
        </section>

        <div v-if="editing" class="music-edit">
          <p class="music-edit-lead">
            专辑名、专辑艺人、艺人、年份和流派会写入这张专辑的全部曲目；曲目标题只改对应的文件。
          </p>
          <div class="music-edit-fields">
            <TextField v-model="edit.album" label="专辑名" :disabled="writing" />
            <TextField v-model="edit.album_artist" label="专辑艺人" :disabled="writing" />
            <TextField v-model="edit.artist" label="艺人" :disabled="writing" />
            <TextField
              v-model="edit.year"
              label="年份"
              input-mode="numeric"
              placeholder="留空或 0 表示清除"
              :disabled="writing"
            />
            <TextField v-model="edit.genre" label="流派" :disabled="writing" />
          </div>
          <p v-if="editError" class="music-inline-error" role="alert">{{ editError }}</p>
        </div>

        <section v-if="!release" class="music-tracks" aria-label="曲目列表">
          <div class="music-tracks-head">
            <h2 class="music-tracks-title">曲目</h2>
            <span class="music-tracks-count">{{ props.files.length }} 首</span>
          </div>
          <ol class="music-track-list">
            <li
              v-for="(file, index) in props.files"
              :key="file.path"
              class="music-track"
            >
              <span class="music-track-index">
                <span class="music-track-num">{{ trackNumber(file.tags, index) }}</span>
                <span v-if="file.tags.disc !== null" class="music-track-disc">
                  碟 {{ file.tags.disc }}
                </span>
              </span>
              <div class="music-track-main">
                <input
                  v-if="editing"
                  v-model="edit.titles[index]"
                  class="music-track-input"
                  type="text"
                  :aria-label="`第 ${trackNumber(file.tags, index)} 首曲目标题`"
                  :disabled="writing"
                />
                <span v-else class="music-track-title">
                  {{ file.tags.title?.trim() || '—' }}
                </span>
                <span class="music-track-path" :title="file.relative_path">
                  {{ file.relative_path }}
                </span>
              </div>
              <span class="music-track-duration num">
                {{ formatTrackDuration(file.tags.duration_secs) }}
              </span>
            </li>
          </ol>
        </section>

        <div v-if="editing" class="music-edit-footer">
          <div class="music-edit-footer-actions">
            <AppButton
              label="保存到文件"
              variant="pri"
              :state="writing ? 'loading' : 'idle'"
              :loading-text="writeLoadingText"
              :disabled="writing || editPending.length === 0"
              @click="saveEdit"
            />
            <AppButton label="取消" variant="sec" :disabled="writing" @click="cancelEdit" />
          </div>
          <p v-if="!writing" class="music-edit-hint">
            {{ editPending.length > 0 ? `将写入 ${editPending.length} 首曲目` : '没有改动' }}
          </p>
        </div>

        <template v-if="release">
          <div class="music-diff">
            <p class="music-diff-title">写入后的变化</p>
            <dl class="music-diff-grid">
              <div
                v-for="field in diffFields"
                :key="field.label"
                class="music-diff-field"
              >
                <dt class="music-diff-label">{{ field.label }}</dt>
                <dd class="music-diff-values">
                  <del>{{ field.oldValue }}</del>
                  <Icon name="right" class="music-diff-arrow" />
                  <strong>{{ field.newValue }}</strong>
                </dd>
              </div>
            </dl>

            <ol class="music-diff-tracks">
              <li v-for="row in diffTracks" :key="row.key" class="music-diff-track">
                <span class="music-track-num">{{ row.number }}</span>
                <span class="music-diff-track-values">
                  <del v-if="row.oldTitle !== null">{{ row.oldTitle }}</del>
                  <Icon
                    v-if="row.oldTitle !== null && row.newTitle !== null"
                    name="right"
                    class="music-diff-arrow"
                  />
                  <strong v-if="row.newTitle !== null">{{ row.newTitle }}</strong>
                  <span v-else class="music-diff-missing">没有对应的新曲目</span>
                </span>
              </li>
            </ol>
          </div>

          <div class="music-match-confirm">
            <AppButton
              :label="`写入 ${matchPending.length} 首曲目`"
              variant="pri"
              :state="writing ? 'loading' : 'idle'"
              :loading-text="writeLoadingText"
              :disabled="writing || matchPending.length === 0"
              @click="writeMatch"
            />
            <p v-if="!writing && matchPending.length === 0" class="music-edit-hint">
              没有需要写入的改动
            </p>
          </div>
        </template>
      </div>
    </div>
  </div>
</template>
