<script setup lang="ts">
import { ref, watch } from 'vue'
import { errorMessage, musicApi } from '../../api/client'
import type { MusicRelease, MusicSearchItem } from '../../api/types'
import AppButton from '../AppButton.vue'
import Icon from '../Icon.vue'
import SegmentedControl from '../SegmentedControl.vue'
import { formatNumber, formatScore } from '../../lib/format'
import {
  formatReleaseDate,
  formatTrackDuration,
  labelsText,
  releaseTrackNumber,
} from '../../lib/music'

const kindOptions = [
  { value: 'release', label: '专辑' },
  { value: 'recording', label: '曲目' },
]

const query = ref('')
const kind = ref('release')
const searching = ref(false)
const searched = ref(false)
const results = ref<MusicSearchItem[]>([])
const total = ref(0)
const error = ref<string | null>(null)
const inputError = ref<string | null>(null)

const detailItem = ref<MusicSearchItem | null>(null)
const detailRelease = ref<MusicRelease | null>(null)
const detailLoading = ref(false)
const detailError = ref<string | null>(null)

let searchToken = 0
let detailToken = 0

watch(query, (value) => {
  if (value.trim() !== '') inputError.value = null
})

function kindLabel(value: string): string {
  if (value === 'release') return '专辑'
  if (value === 'recording') return '曲目'
  if (value === 'artist') return '艺术家'
  return '音乐'
}

function scoreText(score: number | null): string {
  return score === null || !Number.isFinite(score) ? '—' : formatScore(score)
}

function closeDetail(): void {
  detailToken += 1
  detailItem.value = null
  detailRelease.value = null
  detailError.value = null
  detailLoading.value = false
}

function setKind(value: string): void {
  if (value === kind.value) return
  kind.value = value
  // 换类型后旧结果不再适用；正在进行的搜索也一并作废。
  searchToken += 1
  searching.value = false
  searched.value = false
  results.value = []
  total.value = 0
  error.value = null
  closeDetail()
}

async function submitSearch(): Promise<void> {
  if (searching.value) return
  const q = query.value.trim()
  if (!q) {
    inputError.value = '先输入要搜索的专辑或曲目'
    return
  }
  inputError.value = null
  closeDetail()
  const token = ++searchToken
  searching.value = true
  searched.value = false
  results.value = []
  total.value = 0
  error.value = null
  try {
    const response = await musicApi.search({ q, kind: kind.value, limit: 20 })
    if (token !== searchToken) return
    results.value = response.items
    total.value = response.total
    searched.value = true
  } catch (err) {
    if (token !== searchToken) return
    error.value = errorMessage(err, '搜索失败，请稍后重试')
  } finally {
    if (token === searchToken) searching.value = false
  }
}

async function openRelease(item: MusicSearchItem): Promise<void> {
  // recording 的 mbid 不是 release mbid，只有发行版结果才请求详情。
  if (item.kind !== 'release') return
  const token = ++detailToken
  detailItem.value = item
  detailRelease.value = null
  detailError.value = null
  detailLoading.value = true
  try {
    const release = await musicApi.release(item.mbid)
    if (token !== detailToken) return
    detailRelease.value = release
  } catch (err) {
    if (token !== detailToken) return
    detailError.value = errorMessage(err, '发行版详情没有加载出来，请稍后重试')
  } finally {
    if (token === detailToken) detailLoading.value = false
  }
}
</script>

<template>
  <div class="wrap">
    <header class="ph">
      <div>
        <h1>音乐</h1>
        <p class="music-lead">搜索 MusicBrainz 上的专辑和曲目，查看发行版详情。</p>
      </div>
    </header>

    <section class="music-search" aria-label="MusicBrainz 搜索">
      <form class="music-search-form" role="search" @submit.prevent="submitSearch">
        <label class="music-search-label" for="music-search-input">搜索 MusicBrainz</label>
        <div class="music-search-row">
          <div class="music-search-box">
            <Icon name="search" />
            <input
              id="music-search-input"
              v-model="query"
              type="search"
              name="q"
              placeholder="专辑或曲目名称"
              autocomplete="off"
              spellcheck="false"
              enterkeyhint="search"
              :disabled="searching"
            />
          </div>
          <SegmentedControl
            :model-value="kind"
            :options="kindOptions"
            aria-label="搜索类型"
            @update:model-value="setKind"
          />
          <AppButton
            class="music-search-submit"
            label="搜索"
            variant="pri"
            type="submit"
            :state="searching ? 'loading' : 'idle'"
            loading-text="搜索中…"
            :disabled="searching"
          />
        </div>
        <p v-if="inputError" class="music-inline-error" role="alert">{{ inputError }}</p>
      </form>
    </section>

    <section v-if="detailItem" class="music-release" aria-label="发行版详情">
      <button type="button" class="music-back-link" @click="closeDetail">
        <Icon name="left" />
        <span>返回搜索结果</span>
      </button>

      <p v-if="detailLoading" class="music-status" role="status">正在加载发行版详情</p>
      <div v-else-if="detailError" class="music-error" role="alert">
        <p>{{ detailError }}</p>
        <AppButton
          label="重试"
          variant="sec"
          size="sm"
          @click="openRelease(detailItem)"
        />
      </div>
      <template v-else-if="detailRelease">
        <header class="music-release-head">
          <h2 class="music-release-title">{{ detailRelease.title }}</h2>
          <p class="music-release-artist">{{ detailRelease.artist || '—' }}</p>
        </header>

        <dl class="music-release-meta">
          <div>
            <dt>发行日期</dt>
            <dd>{{ formatReleaseDate(detailRelease.date) }}</dd>
          </div>
          <div>
            <dt>地区</dt>
            <dd>{{ detailRelease.country || '—' }}</dd>
          </div>
          <div>
            <dt>厂牌</dt>
            <dd>{{ labelsText(detailRelease.labels) }}</dd>
          </div>
          <div>
            <dt>状态</dt>
            <dd>{{ detailRelease.status || '—' }}</dd>
          </div>
        </dl>

        <div class="music-tracks">
          <div class="music-tracks-head">
            <h3 class="music-tracks-title">曲目</h3>
            <span class="music-tracks-count">{{ detailRelease.tracks.length }} 首</span>
          </div>
          <p v-if="detailRelease.tracks.length === 0" class="music-muted">
            这个发行版没有曲目信息
          </p>
          <ol v-else class="music-track-list">
            <li
              v-for="(track, index) in detailRelease.tracks"
              :key="`${track.id ?? 'track'}-${index}`"
              class="music-track"
            >
              <span class="music-track-index">
                <span class="music-track-num">{{ releaseTrackNumber(track, index) }}</span>
              </span>
              <div class="music-track-main">
                <span class="music-track-title">{{ track.title || '—' }}</span>
                <span class="music-track-artist">
                  {{ track.artist || detailRelease.artist || '—' }}
                </span>
              </div>
              <span class="music-track-duration num">
                {{ formatTrackDuration(track.duration_secs) }}
              </span>
            </li>
          </ol>
        </div>
      </template>
    </section>

    <section v-else class="music-results" aria-label="搜索结果">
      <p v-if="searching" class="music-status" role="status">正在搜索 MusicBrainz</p>
      <div v-else-if="error" class="music-error" role="alert">
        <p>{{ error }}</p>
        <AppButton label="重试" variant="sec" size="sm" @click="submitSearch" />
      </div>
      <template v-else-if="searched">
        <div v-if="results.length === 0" class="music-empty">
          <span class="music-empty-icon" aria-hidden="true"><Icon name="search" /></span>
          <p class="music-empty-title">没有找到相关结果</p>
          <p class="music-empty-desc">换一个关键词，或切换专辑和曲目再试一次。</p>
        </div>
        <template v-else>
          <div class="music-results-head">
            <h2 class="music-tracks-title">搜索结果</h2>
            <span class="music-tracks-count">
              {{
                total > results.length
                  ? `共 ${formatNumber(total)} 条，显示前 ${results.length} 条`
                  : `共 ${formatNumber(total)} 条`
              }}
            </span>
          </div>
          <ul class="music-result-list">
            <li
              v-for="item in results"
              :key="`${item.kind}-${item.mbid}`"
              class="music-result"
            >
              <div class="music-result-main">
                <b class="music-result-title">{{ item.title }}</b>
                <p class="music-result-meta">
                  <span>{{ item.artist || '—' }}</span>
                  <span v-if="item.album">{{ item.album }}</span>
                  <span v-if="item.year !== null">{{ item.year }}</span>
                  <span>{{ kindLabel(item.kind) }}</span>
                  <span v-if="item.duration_secs !== null" class="num">
                    {{ formatTrackDuration(item.duration_secs) }}
                  </span>
                </p>
              </div>
              <div class="music-result-side">
                <span class="music-result-score">
                  <small>匹配分</small>
                  <b class="num">{{ scoreText(item.score) }}</b>
                </span>
                <AppButton
                  v-if="item.kind === 'release'"
                  label="查看曲目"
                  variant="sec"
                  size="sm"
                  @click="openRelease(item)"
                />
              </div>
            </li>
          </ul>
        </template>
      </template>
      <p v-else class="music-muted music-search-hint">
        输入专辑或曲目名称开始搜索。
      </p>
    </section>
  </div>
</template>
