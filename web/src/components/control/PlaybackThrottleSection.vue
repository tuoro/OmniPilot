<script setup lang="ts">
import { computed, ref } from 'vue'
import {
  downloadersApi,
  errorMessage,
  extractFieldErrors,
  playbackThrottleApi,
} from '../../api/client'
import type {
  DownloaderChoice,
  PlaybackThrottleCheck,
  PlaybackThrottleDirection,
  PlaybackThrottleDownloader,
  PlaybackThrottlePatch,
  PlaybackThrottleStatus,
} from '../../api/types'
import { formatSpeed } from '../../lib/format'
import { usePoller } from '../../lib/poller'
import AppButton from '../AppButton.vue'
import AsyncState from '../AsyncState.vue'
import FilterChip from '../FilterChip.vue'
import Fold from '../Fold.vue'
import Icon from '../Icon.vue'
import TextField from '../TextField.vue'
import ToggleSwitch from '../ToggleSwitch.vue'
import SettingLine from './SettingLine.vue'

interface NumberDef {
  key:
    | 'total_upload_kib'
    | 'wan_safety_factor'
    | 'min_upload_floor_kib'
    | 'lan_download_limit_kib'
    | 'cooldown_secs'
  label: string
  unit: string
  hint: string
  /** 界面上的 1 等于接口里的多少。 */
  scale: number
  min: number
  max: number
  /** 值为 0 时显示的内容；没有就是不能为 0。 */
  none?: string
  /** 默认值（接口单位）。 */
  initial: number
}

const NUMBERS: Record<'main' | 'details', readonly NumberDef[]> = {
  main: [
    {
      key: 'total_upload_kib',
      label: '宽带上行速度',
      unit: 'Mbps',
      hint: '按运营商给的上行速度填。外网播放时，先给播放留够，剩下的才给做种。',
      scale: 1_000_000 / 8192,
      min: 1,
      max: 8000,
      none: '没有填写',
      initial: 0,
    },
    {
      key: 'lan_download_limit_kib',
      label: '局域网播放时，下载最多',
      unit: 'MB/s',
      hint: '局域网里有人播放时，所有下载器加起来最多下这么快。',
      scale: 1024,
      min: 0.1,
      max: 900,
      none: '不限制',
      initial: 0,
    },
  ],
  details: [
    {
      key: 'wan_safety_factor',
      label: '给播放预留',
      unit: '倍码率',
      hint: '留得比影片码率多一点，画面更稳。可以填 1 到 3。',
      scale: 1,
      min: 1,
      max: 3,
      initial: 1.5,
    },
    {
      key: 'min_upload_floor_kib',
      label: '做种至少保留',
      unit: 'KB/s',
      hint: '上行再紧张，也给做种留这么多。所有下载器合计。',
      scale: 1,
      min: 1,
      max: 1_000_000,
      initial: 256,
    },
    {
      key: 'cooldown_secs',
      label: '播放结束后，多久恢复',
      unit: '秒',
      hint: '等一会儿再恢复，换下一集时速度不会忽高忽低。可以填 5 到 600。',
      scale: 1,
      min: 5,
      max: 600,
      initial: 45,
    },
  ],
}

const CHECK_EVERY_MS = 30_000

const status = ref<PlaybackThrottleStatus | null>(null)
const checks = ref<PlaybackThrottleCheck[]>([])
const loadError = ref('')
const stale = ref(false)

const turningTo = ref<boolean | null>(null)
const toggleError = ref('')
const openKey = ref<string | null>(null)
const showDetails = ref(false)
const draft = ref('')
const pickedIds = ref<number[]>([])
const choices = ref<DownloaderChoice[]>([])
const busy = ref<'save' | 'clear' | null>(null)
const rowError = ref('')
const restoring = ref(false)
/** 在这里点过恢复：到这次播放全部结束前，后端不会再限速。 */
const released = ref(false)

const config = computed(() => status.value?.config ?? null)
const enabled = computed(() => turningTo.value ?? config.value?.enabled ?? false)
const limited = computed(
  () =>
    status.value?.downloaders.filter(
      (item) =>
        item.upload.applied_limit_bytes !== null || item.download.applied_limit_bytes !== null,
    ) ?? [],
)
/** 用户自己在下载器里关掉了限速，要等他重新打开。 */
const switchedOff = (direction: PlaybackThrottleDirection): boolean =>
  direction.diagnostic === 'limit_disabled'
const sessions = computed(() =>
  status.value ? status.value.wan_sessions + status.value.lan_sessions : 0,
)

// ---- 读取 ----

/** 保存期间发出的轮询可能带着旧设置回来，按序号丢弃。 */
let writes = 0

function accept(next: PlaybackThrottleStatus): void {
  status.value = next
  stale.value = false
  loadError.value = ''
  if (next.wan_sessions + next.lan_sessions === 0) released.value = false
}

let checkedAt = 0

async function check(): Promise<void> {
  checkedAt = Date.now()
  try {
    checks.value = (await playbackThrottleApi.check()).downloaders
  } catch {
    checks.value = []
  }
}

const poller = usePoller({
  task: async (signal) => {
    const before = writes
    const next = await playbackThrottleApi.status({ signal })
    if (before !== writes) return
    accept(next)
    if (next.config.enabled && Date.now() - checkedAt >= CHECK_EVERY_MS) void check()
  },
  interval: () => {
    if (!status.value?.config.enabled && limited.value.length === 0) return 30_000
    if (status.value?.restore_pending_secs != null) return 1000
    return sessions.value > 0 || limited.value.length > 0 ? 3000 : 8000
  },
  onError: (error) => {
    if (status.value) stale.value = true
    else loadError.value = errorMessage(error, '限速设置没有读出来')
  },
})

// ---- 保存 ----

async function write(send: () => Promise<PlaybackThrottleStatus>): Promise<void> {
  writes += 1
  try {
    accept(await send())
  } finally {
    writes += 1
    poller.reschedule()
  }
}

async function toggle(next: boolean): Promise<void> {
  if (turningTo.value !== null) return
  turningTo.value = next
  toggleError.value = ''
  openKey.value = null
  try {
    await write(() => playbackThrottleApi.update({ enabled: next }))
    if (next) void check()
  } catch (error) {
    toggleError.value = errorMessage(error, '开关没有保存')
  } finally {
    turningTo.value = null
  }
}

function shown(def: NumberDef): string {
  const raw = config.value?.[def.key] ?? 0
  return String(Number((raw / def.scale).toFixed(2)))
}

function numberText(def: NumberDef): string {
  if (def.none && config.value?.[def.key] === 0) return def.none
  return `${shown(def)} ${def.unit}`
}

function toggleOpen(key: string, value = ''): void {
  rowError.value = ''
  draft.value = value
  openKey.value = openKey.value === key ? null : key
}

async function save(
  key: string,
  patch: PlaybackThrottlePatch,
  kind: 'save' | 'clear' = 'save',
): Promise<boolean> {
  if (busy.value) return false
  busy.value = kind
  rowError.value = ''
  try {
    await write(() => playbackThrottleApi.update(patch))
    openKey.value = null
    return true
  } catch (error) {
    rowError.value = extractFieldErrors(error)[key] ?? errorMessage(error, '没有保存成功')
    return false
  } finally {
    busy.value = null
  }
}

function saveNumber(def: NumberDef): void {
  const value = Number(draft.value.trim())
  if (!draft.value.trim() || !(value >= def.min && value <= def.max)) {
    rowError.value = `请填 ${def.min} 到 ${def.max} 之间的数`
    return
  }
  const raw = value * def.scale
  void save(def.key, { [def.key]: def.key === 'wan_safety_factor' ? raw : Math.round(raw) })
}

// ---- 作用于哪些下载器 ----

const scopeText = computed(() => {
  const ids = config.value?.downloader_ids ?? []
  if (ids.length === 0) return '全部'
  const names = status.value?.downloaders.filter((item) => ids.includes(item.downloader_id)) ?? []
  return names.map((item) => item.name).join('、') || `${ids.length} 台`
})

async function openScope(): Promise<void> {
  toggleOpen('downloader_ids')
  if (openKey.value === null) return
  pickedIds.value = [...(config.value?.downloader_ids ?? [])]
  try {
    const { items } = await downloadersApi.list({ page: 1, page_size: 200 })
    choices.value = items
    pickedIds.value = pickedIds.value.filter((id) => items.some((item) => item.id === id))
  } catch (error) {
    rowError.value = errorMessage(error, '下载器列表没有加载出来')
  }
}

function pick(id: number): void {
  pickedIds.value = pickedIds.value.includes(id)
    ? pickedIds.value.filter((item) => item !== id)
    : [...pickedIds.value, id]
}

async function saveScope(): Promise<void> {
  if (await save('downloader_ids', { downloader_ids: pickedIds.value })) void check()
}

// ---- 现在的状态 ----

async function restore(): Promise<void> {
  restoring.value = true
  rowError.value = ''
  try {
    await write(() => playbackThrottleApi.restore())
    released.value = sessions.value > 0
  } catch (error) {
    toggleError.value = errorMessage(error, '没有恢复成功')
  } finally {
    restoring.value = false
  }
}

const now = computed(() => {
  const { wan_sessions: wan = 0, lan_sessions: lan = 0, restore_pending_secs: wait } =
    status.value ?? {}
  const limiting = limited.value.some(({ upload, download }) =>
    [upload, download].some((item) => item.applied_limit_bytes !== null && !switchedOff(item)),
  )
  const places = [wan && `外网 ${wan} 台`, lan && `局域网 ${lan} 台`].filter(Boolean)
  if (places.length > 0) {
    return { title: limiting ? '正在限速' : '没有限速', sub: `${places.join('，')}正在播放` }
  }
  if (!limiting) return { title: '没有人在播放' }
  return {
    title: '播放结束了',
    sub: wait == null ? '正在恢复原来的速度' : `${wait} 秒后恢复原来的速度`,
  }
})

const limitText = (direction: PlaybackThrottleDirection): string =>
  switchedOff(direction) ? '已关闭' : formatSpeed(direction.applied_limit_bytes ?? 0)

interface Note {
  text: string
  warn?: boolean
}

function unreachable({ downloader_id: id, upload, download }: PlaybackThrottleDownloader): boolean {
  return (
    upload.diagnostic === 'check_failed' ||
    download.diagnostic === 'check_failed' ||
    checks.value.some((entry) => entry.downloader_id === id && !entry.ok)
  )
}

/** 限了速却没压住：说出实际速度，是 qBittorrent 的选项造成的就带上怎么改。 */
function exceeded(item: PlaybackThrottleDownloader): Note[] {
  const over = [
    { label: '上传', ...item.upload },
    { label: '下载', ...item.download },
  ].filter((direction) => direction.verification_ok === false)
  if (over.length === 0) return []
  const speeds = over.map(({ label, observed_bps: speed }) => `${label} ${formatSpeed(speed ?? 0)}`)
  const loose = checks.value.some(
    (entry) => entry.downloader_id === item.downloader_id && entry.tcp_overhead_limited === false,
  )
  const advice = loose
    ? '，可以在 qBittorrent 的速度设置里勾选「对传送总开销进行速度限制」'
    : ''
  return [{ text: `${item.name} 实际${speeds.join('、')}，超过了限速${advice}`, warn: true }]
}

const notes = computed<Note[]>(() => {
  const current = status.value
  if (!current) return []
  const list: Note[] = []
  if (stale.value) list.push({ text: '状态没有更新出来，正在重试', warn: true })
  if (!current.config.enabled) return list
  if (released.value && limited.value.length === 0) {
    list.push({ text: '已经恢复，这次播放结束前不再限速' })
  }
  if (!current.config.total_upload_kib) {
    list.push({ text: '填了宽带上行速度，外网播放时才会限速', warn: true })
  }
  if (current.downloaders.length === 0) {
    list.push({ text: '没有可以限速的下载器，请先启用一台', warn: true })
  }
  for (const item of current.downloaders) {
    if (unreachable(item)) list.push({ text: `连不上 ${item.name}，正在重试`, warn: true })
    else list.push(...exceeded(item))
    if (switchedOff(item.upload) || switchedOff(item.download)) {
      list.push({ text: `你在 ${item.name} 里关掉了限速，重新打开后会继续` })
    }
  }
  for (const entry of checks.value) {
    if (entry.utp_rate_limited !== false) continue
    list.push({
      text: `${entry.name} 有一部分上传不受限速控制，请在 qBittorrent 的速度设置里勾选「对 µTP 协议进行速度限制」`,
      warn: true,
    })
  }
  return list
})

const viewState = computed(() => (status.value ? 'ready' : loadError.value ? 'error' : 'loading'))
</script>

<template>
  <section class="sct" aria-label="播放时自动限速">
    <div class="section-head">
      <div class="sh">
        <h2>播放时自动限速</h2>
        <span class="s">有人用内置媒体服务看片时，给播放让出带宽</span>
      </div>
      <ToggleSwitch
        v-if="status"
        :model-value="enabled"
        ariaLabel="播放时自动限速"
        :disabled="turningTo !== null"
        @update:model-value="toggle"
      />
    </div>

    <AsyncState
      :state="viewState"
      loading-title="正在读取限速设置"
      error-title="限速设置没有读出来"
      :error-message="loadError"
      skeleton="rows"
      :rows="1"
      @retry="poller.trigger()"
    >
      <Fold :open="toggleError !== ''">
        <p class="admin-hint warn setting-note" role="alert">{{ toggleError }}</p>
      </Fold>

      <Fold class="card-fold" :open="enabled || limited.length > 0">
        <div class="now-card" :class="{ busy: sessions > 0 || limited.length > 0 }">
          <div class="now-head">
            <div>
              <p class="now-title">{{ now.title }}</p>
              <p v-if="now.sub" class="now-sub">{{ now.sub }}</p>
            </div>
            <AppButton
              v-if="limited.length > 0"
              label="立即恢复"
              variant="sec"
              size="xs"
              :state="restoring ? 'loading' : 'idle'"
              loading-text="恢复中…"
              @click="restore"
            />
          </div>
          <dl v-if="limited.length > 0" class="now-limits">
            <div v-for="item in limited" :key="item.downloader_id">
              <dt class="el">{{ item.name }}</dt>
              <dd v-if="item.upload.applied_limit_bytes">
                <span role="img" aria-label="上传">↑</span> {{ limitText(item.upload) }}
              </dd>
              <dd v-if="item.download.applied_limit_bytes">
                <span role="img" aria-label="下载">↓</span> {{ limitText(item.download) }}
              </dd>
            </div>
          </dl>
          <p v-for="note in notes" :key="note.text" class="admin-hint" :class="{ warn: note.warn }">
            {{ note.text }}
          </p>
        </div>
      </Fold>

      <Fold
        v-for="(items, group) in NUMBERS"
        :key="group"
        class="card-fold"
        :open="enabled && (group === 'main' || showDetails)"
      >
        <div class="admin-list">
          <SettingLine
            v-for="def in items"
            :key="def.key"
            :label="def.label"
            :value="numberText(def)"
            :open="openKey === def.key"
            :busy="openKey === def.key ? busy : null"
            :hint="def.hint"
            :clear-label="
              config?.[def.key] === def.initial ? undefined : def.none ? '清除' : '恢复默认'
            "
            @toggle="toggleOpen(def.key, config?.[def.key] ? shown(def) : '')"
            @save="saveNumber(def)"
            @clear="save(def.key, { [def.key]: def.initial }, 'clear')"
          >
            <TextField
              v-model="draft"
              :aria-label="def.label"
              :suffix="def.unit"
              input-mode="decimal"
              :error="(openKey === def.key && rowError) || undefined"
              @update:model-value="rowError = ''"
            />
          </SettingLine>
          <template v-if="group === 'main'">
            <SettingLine
              label="给哪些下载器限速"
              :value="scopeText"
              :open="openKey === 'downloader_ids'"
              :busy="openKey === 'downloader_ids' ? busy : null"
              @toggle="openScope"
              @save="saveScope"
            >
              <div class="setting-picks">
                <FilterChip
                  label="全部"
                  :model-value="pickedIds.length === 0 ? 'include' : 'off'"
                  @update:model-value="pickedIds = []"
                />
                <FilterChip
                  v-for="item in choices"
                  :key="item.id"
                  :label="item.name"
                  :model-value="pickedIds.includes(item.id) ? 'include' : 'off'"
                  @update:model-value="pick(item.id)"
                />
                <p
                  v-if="openKey === 'downloader_ids' && rowError"
                  class="admin-hint warn"
                  role="alert"
                >
                  {{ rowError }}
                </p>
              </div>
            </SettingLine>
            <div class="setting-row">
              <button
                type="button"
                class="setting-line more"
                :aria-expanded="showDetails"
                @click="showDetails = !showDetails"
              >
                <span class="setting-label">更多设置</span>
                <Icon name="right" class="setting-go" />
              </button>
            </div>
          </template>
        </div>
      </Fold>
    </AsyncState>
  </section>
</template>
